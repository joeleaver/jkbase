//! The policy socket's connection, read so that no descriptor the edge passes is ever closed on
//! the runtime (P0-MAIL edge-compromise model: the edge is assumed hostile).
//!
//! **The hole.** The edge can attach `SCM_RIGHTS` descriptors to anything it writes. A plain
//! `read` has no room for them, so the kernel closes them in the reading thread (`MSG_CTRUNC`
//! path: the files are put on return to user space, in our task); closing a stream with such
//! bytes still queued does the same. A passed TCP socket with `SO_LINGER` and unacked data makes
//! each of those closes wait out the linger on a tokio worker: the proxy and control API, for
//! every tenant, stall behind it.
//!
//! **The shape.** [`EdgeStream`] reads with `recvmsg` into a control buffer that holds the most
//! one read can carry (one `SCM_RIGHTS` of `SCM_MAX_FD`), so every passed descriptor lands in our
//! table, is handed to [`release`] (never closed here), and the connection fails: the policy
//! protocol never carries descriptors, so any is hostile. The stream itself is [`Released`] on
//! drop, so the queue purge of its final close runs off the runtime too. The listener refuses
//! descriptors outright with `SO_PASSRIGHTS=0` where the kernel has it (6.16+; prod's 6.8 does
//! not, hence the rest). Out-of-band bytes are read inline ([`EdgeStream::new`]), so their
//! descriptors take the same path.
//!
//! Residual: past `RLIMIT_NOFILE` the kernel can't install what we were passed and closes the
//! overflow in our thread (still `MSG_CTRUNC`); nothing short of not reading avoids that.

use jkbase_control::mail::release::{Released, release};
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};
use tokio::net::UnixStream;

/// The kernel's per-message descriptor cap (`SCM_MAX_FD`): a Unix stream read stops at the first
/// skb carrying descriptors, so one read never brings more.
const SCM_MAX_FD: usize = 253;
/// Room for a full `SCM_RIGHTS` (`CMSG_SPACE(253 * 4)` = 1032) with headroom, `u64`-aligned. We
/// enable no other control message (`SO_PASSCRED`, `SO_PASSSEC`, `SO_PASSPIDFD` all off).
const CONTROL_WORDS: usize = (SCM_MAX_FD * size_of::<RawFd>()) / 8 + 32;

/// An accepted policy-socket connection; see the module docs.
pub(crate) struct EdgeStream(Released<UnixStream>);

impl EdgeStream {
    /// Wrap an accepted connection, before its first read. `SO_OOBINLINE` first: without it a
    /// read reaching an out-of-band byte (`MSG_OOB`, `CONFIG_AF_UNIX_OOB`, on in Ubuntu's 6.8)
    /// frees that skb, and the descriptors attached to it, in our thread, with no control message
    /// and no `MSG_CTRUNC` to show for it. Inline, the byte and its `SCM_RIGHTS` arrive like any
    /// other and are refused below. Accepted sockets don't inherit the flag, hence per stream.
    /// On failure the stream is released and the connection refused.
    pub(crate) fn new(stream: UnixStream) -> io::Result<Self> {
        let stream = Released::new(stream);
        let on: libc::c_int = 1;
        // SAFETY: setsockopt with a correctly sized int on a socket we own.
        let rc = unsafe {
            libc::setsockopt(
                stream.get_ref().as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_OOBINLINE,
                (&raw const on).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(EdgeStream(stream))
    }
}

/// `SO_PASSRIGHTS` (asm-generic value; `libc` doesn't name it yet).
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const SO_PASSRIGHTS: libc::c_int = 83;

/// Refuse `SCM_RIGHTS` on `fd` (the listener: accepted sockets inherit it, so a sender's
/// `sendmsg` fails before anything reaches us). `Ok(false)`: this kernel has no such option
/// (before 6.16), and [`EdgeStream`] is the whole defence.
pub(crate) fn refuse_passed_fds(fd: RawFd) -> io::Result<bool> {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        let off: libc::c_int = 0;
        // SAFETY: setsockopt with a correctly sized int on a socket the caller owns.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                SO_PASSRIGHTS,
                (&raw const off).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOPROTOOPT) {
            return Ok(false);
        }
        Err(e)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = fd;
        Ok(false)
    }
}

/// One `recvmsg` into `dst`. Any descriptor that came with it is released and the read fails;
/// so does a truncated control buffer (the kernel already dropped what didn't fit).
fn recv_refusing_fds(fd: RawFd, dst: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
    let mut control = [0u64; CONTROL_WORDS];
    let mut iov = libc::iovec {
        iov_base: dst.as_mut_ptr().cast(),
        iov_len: dst.len(),
    };
    // SAFETY: a zeroed msghdr is valid; every pointer set below outlives the call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = size_of_val(&control) as _;
    // SAFETY: fd is the caller's open socket; msg describes buffers we own. CLOEXEC so a passed
    // descriptor can't leak into a child spawned before it is released.
    let n = unsafe { libc::recvmsg(fd, &mut msg, libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel filled msg_control/msg_controllen; we read it with the CMSG macros.
    let (passed, other) = unsafe { take_rights(&msg) };
    let truncated = msg.msg_flags & libc::MSG_CTRUNC != 0;
    if passed.is_empty() && !other && !truncated {
        return Ok(n as usize);
    }
    tracing::warn!(
        passed = passed.len(),
        truncated,
        "mail edge passed descriptors on the policy socket; dropping the connection"
    );
    release(passed);
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "descriptors passed on the mail policy socket",
    ))
}

/// Every `SCM_RIGHTS` descriptor in `msg`, now ours; `true` alongside if any other control
/// message came (none is enabled, so that too is refused).
///
/// # Safety
/// `msg` was just filled by `recvmsg`.
unsafe fn take_rights(msg: &libc::msghdr) -> (Vec<OwnedFd>, bool) {
    let mut fds = Vec::new();
    let mut other = false;
    // SAFETY: the CMSG macros walk the buffer the kernel bounded with msg_controllen.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let bytes = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                for i in 0..bytes / size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                }
            } else {
                other = true;
            }
            c = libc::CMSG_NXTHDR(msg, c);
        }
    }
    (fds, other)
}

impl AsyncRead for EdgeStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let s = self.0.get_ref();
        loop {
            ready!(s.poll_read_ready(cx))?;
            // SAFETY: recvmsg writes only initialized bytes, and we mark only the `n` it wrote.
            let dst = unsafe { buf.unfilled_mut() };
            match s.try_io(Interest::READABLE, || recv_refusing_fds(s.as_raw_fd(), dst)) {
                Ok(n) => {
                    // SAFETY: the kernel initialized the first `n` bytes of `dst`.
                    unsafe { buf.assume_init(n) };
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

impl AsyncWrite for EdgeStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(self.0.get_mut()).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(self.0.get_mut()).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.get_ref().is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.0.get_mut()).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.0.get_mut()).poll_shutdown(cx)
    }
}

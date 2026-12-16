//! The edge's side of submission attestation (`jkbase_common::mail_attest`): hand jkbase-server
//! the accepted submission socket itself, over `SCM_RIGHTS` on the attestation socket, and read
//! its answer. The edge never tells the server an address; the server reads the peer from the
//! socket and closes its copy.

use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::path::Path;
use std::time::Duration;

use jkbase_common::mail_attest::{AttestResponse, MAX_ATTEST_RESPONSE};
use tokio::io::{AsyncReadExt, Interest};
use tokio::net::UnixStream;

use crate::policy::PolicyError;

/// One `sendmsg`: the op byte, carrying `fd`. `MSG_NOSIGNAL`: a closed server is an error, not a
/// `SIGPIPE`.
fn send_with_fd(sock: RawFd, op: u8, fd: RawFd) -> io::Result<()> {
    let mut byte = op;
    let mut iov = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    let mut cbuf = [0u64; 4];
    // SAFETY: the control message is built with the libc CMSG macros into `cbuf`, which is
    // u64-aligned and larger than CMSG_SPACE(4); every pointer in `msg` points at a live buffer.
    let n = unsafe {
        let mut msg: libc::msghdr = zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        libc::CMSG_DATA(c).cast::<RawFd>().write_unaligned(fd);
        libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT)
    };
    match n {
        1 => Ok(()),
        n if n < 0 => Err(io::Error::last_os_error()),
        _ => Err(io::Error::new(io::ErrorKind::WriteZero, "short send")),
    }
}

async fn exchange(path: &Path, op: u8, fd: BorrowedFd<'_>) -> io::Result<Vec<u8>> {
    let mut stream = UnixStream::connect(path).await?;
    loop {
        stream.writable().await?;
        match stream.try_io(Interest::WRITABLE, || {
            send_with_fd(stream.as_raw_fd(), op, fd.as_raw_fd())
        }) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            r => break r?,
        }
    }
    let mut out = Vec::new();
    (&mut stream)
        .take(MAX_ATTEST_RESPONSE as u64 + 1)
        .read_to_end(&mut out)
        .await?;
    Ok(out)
}

/// Ask the server about the connection on `fd`. Every failure is retryable from the edge's side
/// (the session answers `421`/`451`); only the server's answer names anyone.
pub async fn attest(
    path: &Path,
    op: u8,
    fd: BorrowedFd<'_>,
    timeout: Duration,
) -> Result<AttestResponse, PolicyError> {
    let out = match tokio::time::timeout(timeout, exchange(path, op, fd)).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err(PolicyError::Retryable(format!("attest: {e}"))),
        Err(_) => return Err(PolicyError::Retryable("attest: timed out".into())),
    };
    if out.len() > MAX_ATTEST_RESPONSE {
        return Err(PolicyError::Retryable("attest: answer too long".into()));
    }
    serde_json::from_slice(&out)
        .map_err(|_| PolicyError::Retryable("attest: unreadable answer".into()))
}

//! Reading a submission connection's peer from the socket itself (`jkbase_common::mail_attest`):
//! the descriptor the edge passes over `SCM_RIGHTS`, and what the kernel says about it. Nothing
//! the edge says about the connection is read; only the socket is.
//!
//! **What this enforces on its own**, whatever the edge does: the descriptor is a TCP stream
//! socket (`SO_DOMAIN`/`SO_TYPE`/`SO_PROTOCOL`), not a listener (`SO_ACCEPTCONN`), in state
//! `ESTABLISHED` (`TCP_INFO`), in this process's network namespace (`SO_NETNS_COOKIE`, so a
//! namespace of the edge's own, with its own `172.16.0.1`, can't stand in), whose local end is
//! exactly the submission listener's address and whose remote end is a tenant address on the
//! bridge (never the gateway, the network or the broadcast address), and which has **heard from
//! its peer lately** ([`PeerRules::fresh`]: `TCP_INFO`'s `tcpi_last_data_recv`, the time since a
//! data segment arrived, or since the handshake completed if none has).
//!
//! **Why fresh.** An `ESTABLISHED` socket says only that nobody has closed it. A VM that connects
//! and is then deleted leaves its socket `ESTABLISHED` for as long as nobody writes to it, and its
//! address goes to the next VM (slots are reused across projects); a held socket would then be
//! read as the new holder's. Data the socket received lately came from whoever holds the address
//! now, or the one before it if the address changed hands since: a stale 4-tuple can't be made to
//! deliver anything (the new holder answers it with `RST`), so the attestation also checks that
//! the data arrived after the current holder took the address (`crate::mail::attest`).
//!
//! **What it relies on the deployment for**: that only a real VM can be the remote end of such a
//! socket. A host process can't make one without binding `172.16.0.1:587`, which systemd holds
//! (no `SO_REUSEPORT`) and which is below 1024 (the edge has no capabilities); the edge's
//! `IPAddressDeny` covers `172.16.0.0/12`, so it can neither connect to a VM nor reach the
//! listener itself; the weak-host rule drops `:587` from anything but the bridge; and the per-TAP
//! ebtables source guard pins each VM to its own address.

use std::io;
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use jkbase_common::mail_attest::{SUBMISSION_ADDR, SUBMISSION_PEERS};

/// The kernel's `TCP_ESTABLISHED` (`include/net/tcp_states.h`); libc doesn't name the states.
const TCP_ESTABLISHED: u8 = 1;

/// What an attested socket must look like.
#[derive(Debug, Clone, Copy)]
pub struct PeerRules {
    /// The listener's address: the socket's local end must be exactly this.
    pub listen: SocketAddrV4,
    /// The tenant network: the remote end must be a host address in it.
    pub peers: (Ipv4Addr, u8),
    /// The socket must have received data (or completed its handshake) at most this long ago.
    pub fresh: Duration,
}

/// [`PeerRules::fresh`] in production. The edge asks at accept (before the banner: the handshake
/// just completed) and as a message's body ends (its last segment just arrived), so a live client
/// is always well inside it.
pub const FRESH: Duration = Duration::from_secs(5);

/// What [`verify_peer`] read from a live submission connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    /// The VM address: the remote end.
    pub ip: Ipv4Addr,
    /// How long ago the socket last received data (or completed its handshake), ms; within
    /// [`PeerRules::fresh`].
    pub idle_ms: u32,
}

impl PeerRules {
    /// Production: `172.16.0.1:587`, peers on `172.16.0.0/24`.
    pub fn submission() -> Self {
        PeerRules {
            listen: SocketAddrV4::new(SUBMISSION_ADDR.0, SUBMISSION_ADDR.1),
            peers: SUBMISSION_PEERS,
            fresh: FRESH,
        }
    }

    fn peer_ok(&self, ip: Ipv4Addr) -> bool {
        let (net, len) = self.peers;
        let mask = if len == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(len.min(32)))
        };
        let (ip_u, net_u) = (u32::from(ip), u32::from(net) & mask);
        ip_u & mask == net_u && ip_u != net_u && ip_u != net_u | !mask && ip != *self.listen.ip()
    }
}

/// Why a descriptor isn't an attested submission connection (logged, never shown to a tenant).
#[derive(Debug, PartialEq, Eq)]
pub enum NotAPeer {
    NotATcpStream,
    Listener,
    NotEstablished,
    /// Nothing received within [`PeerRules::fresh`]: possibly a previous holder's socket.
    Idle,
    OtherNamespace,
    WrongLocalAddress,
    WrongPeer,
    Os(i32),
}

fn os() -> NotAPeer {
    NotAPeer::Os(io::Error::last_os_error().raw_os_error().unwrap_or(0))
}

fn getsockopt<T: Copy>(fd: RawFd, level: i32, name: i32) -> Result<T, NotAPeer> {
    // SAFETY: `T` is a plain C value type the option fills; `len` is its exact size, and the
    // kernel writes at most `len` bytes into it.
    unsafe {
        let mut v: T = zeroed();
        let mut len = size_of::<T>() as libc::socklen_t;
        if libc::getsockopt(fd, level, name, (&raw mut v).cast(), &mut len) != 0 {
            return Err(os());
        }
        Ok(v)
    }
}

fn int_opt(fd: RawFd, level: i32, name: i32) -> Result<i32, NotAPeer> {
    getsockopt::<libc::c_int>(fd, level, name)
}

type NameFn = unsafe extern "C" fn(i32, *mut libc::sockaddr, *mut libc::socklen_t) -> i32;

fn v4_name(fd: RawFd, f: NameFn) -> Result<SocketAddrV4, NotAPeer> {
    // SAFETY: `sa` is a zeroed `sockaddr_in` and `len` its size; the kernel writes at most that.
    let (sa, len) = unsafe {
        let mut sa: libc::sockaddr_in = zeroed();
        let mut len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
        if f(fd, (&raw mut sa).cast(), &mut len) != 0 {
            return Err(os());
        }
        (sa, len)
    };
    if len as usize != size_of::<libc::sockaddr_in>() || sa.sin_family != libc::AF_INET as u16 {
        return Err(NotAPeer::NotATcpStream);
    }
    Ok(SocketAddrV4::new(
        Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr)),
        u16::from_be(sa.sin_port),
    ))
}

/// This process's network namespace, as the kernel names it: the cookie of a socket made here.
fn own_netns_cookie() -> Result<u64, NotAPeer> {
    // SAFETY: a plain socket(2); its result is checked and owned at once.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(os());
    }
    // SAFETY: `fd` is a fresh descriptor nobody else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    getsockopt::<u64>(fd.as_raw_fd(), libc::SOL_SOCKET, libc::SO_NETNS_COOKIE)
}

/// The VM address of an accepted submission connection, or why `fd` isn't one. Fail-closed: an
/// option the kernel can't answer (`SO_NETNS_COOKIE` needs Linux 5.14) refuses. Reads only: the
/// socket's options are the edge's too (one open file description), so nothing is set on it.
pub fn verify_peer(fd: BorrowedFd<'_>, rules: &PeerRules) -> Result<Peer, NotAPeer> {
    let raw = fd.as_raw_fd();
    // SAFETY: fstat into a zeroed struct of the right type.
    let mode = unsafe {
        let mut st: libc::stat = zeroed();
        if libc::fstat(raw, &mut st) != 0 {
            return Err(os());
        }
        st.st_mode
    };
    if mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(NotAPeer::NotATcpStream);
    }
    if int_opt(raw, libc::SOL_SOCKET, libc::SO_DOMAIN)? != libc::AF_INET
        || int_opt(raw, libc::SOL_SOCKET, libc::SO_TYPE)? != libc::SOCK_STREAM
        || int_opt(raw, libc::SOL_SOCKET, libc::SO_PROTOCOL)? != libc::IPPROTO_TCP
    {
        return Err(NotAPeer::NotATcpStream);
    }
    if int_opt(raw, libc::SOL_SOCKET, libc::SO_ACCEPTCONN)? != 0 {
        return Err(NotAPeer::Listener);
    }
    let info: libc::tcp_info = getsockopt(raw, libc::IPPROTO_TCP, libc::TCP_INFO)?;
    if info.tcpi_state != TCP_ESTABLISHED {
        return Err(NotAPeer::NotEstablished);
    }
    let idle_ms = info.tcpi_last_data_recv;
    if u128::from(idle_ms) > rules.fresh.as_millis() {
        return Err(NotAPeer::Idle);
    }
    let theirs = getsockopt::<u64>(raw, libc::SOL_SOCKET, libc::SO_NETNS_COOKIE)?;
    if theirs != own_netns_cookie()? {
        return Err(NotAPeer::OtherNamespace);
    }
    if v4_name(raw, libc::getsockname)? != rules.listen {
        return Err(NotAPeer::WrongLocalAddress);
    }
    let peer = *v4_name(raw, libc::getpeername)?.ip();
    if !rules.peer_ok(peer) {
        return Err(NotAPeer::WrongPeer);
    }
    Ok(Peer { ip: peer, idle_ms })
}

/// Descriptors one message may carry before we call it malformed (more is refused, all closed).
const MAX_FDS: usize = 4;

/// One `recvmsg` on a Unix stream: the op byte and the descriptors it carried, each owned (so
/// every one is closed when dropped, the wanted one included). `Ok(None)` = EOF. A truncated
/// control message is an error: the kernel closed what didn't fit, and the sender sent too much.
/// Blocks as `sock` does. **Call it off the async runtime**: the final close of a descriptor the
/// sender passed (here, for one that didn't fit, or later when one is dropped) runs in the caller's
/// thread and can block for as long as the sender's `SO_LINGER` says (`crate::mail::attest`).
pub fn recv_with_fds(sock: RawFd) -> io::Result<Option<(u8, Vec<OwnedFd>)>> {
    let mut byte = 0u8;
    let mut iov = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    // u64-aligned control buffer, room for MAX_FDS descriptors.
    let mut cbuf = [0u64; 8];
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE((MAX_FDS * size_of::<RawFd>()) as u32) } as usize;
    debug_assert!(space <= size_of::<[u64; 8]>());
    // SAFETY: msghdr is plain data; zeroed is its "nothing set" state.
    let mut msg: libc::msghdr = unsafe { zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    // SAFETY: every pointer in `msg` points at live buffers of the sizes given.
    let n = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut fds = Vec::new();
    // SAFETY: walking the control buffer the kernel filled, with the libc CMSG macros; each
    // SCM_RIGHTS payload is an array of descriptors now ours.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                for i in 0..len / size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control message truncated",
        ));
    }
    if n == 0 {
        return Ok(None);
    }
    Ok(Some((byte, fds)))
}

#[cfg(test)]
#[path = "peer_tests.rs"]
pub(crate) mod tests;

//! [`verify_peer`] on real sockets: loopback stands in for the bridge (rules naming the test
//! listener and `127.0.0.0/8`), and every check refuses the descriptor it exists for.

use super::*;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsFd;

fn rules_for(l: &TcpListener) -> PeerRules {
    let SocketAddr::V4(listen) = l.local_addr().unwrap() else {
        panic!("v4 listener")
    };
    PeerRules {
        listen,
        peers: (Ipv4Addr::new(127, 0, 0, 0), 8),
        fresh: FRESH,
    }
}

/// A TCP connection to `to` from `src` (`TcpStream::connect` can't choose its source address).
pub(crate) fn dial_from(src: Ipv4Addr, to: SocketAddr) -> TcpStream {
    let SocketAddr::V4(to) = to else {
        panic!("v4 listener")
    };
    let sin = |ip: Ipv4Addr, port: u16| {
        // SAFETY: sockaddr_in is plain data.
        let mut sa: libc::sockaddr_in = unsafe { zeroed() };
        sa.sin_family = libc::AF_INET as u16;
        sa.sin_addr.s_addr = u32::from(ip).to_be();
        sa.sin_port = port.to_be();
        sa
    };
    let (from, dest) = (sin(src, 0), sin(*to.ip(), to.port()));
    let len = size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: plain socket/bind/connect on a fresh descriptor, owned at once.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        assert!(fd >= 0);
        let s = TcpStream::from_raw_fd(fd);
        assert_eq!(libc::bind(fd, (&raw const from).cast(), len), 0);
        assert_eq!(libc::connect(fd, (&raw const dest).cast(), len), 0);
        s
    }
}

/// A connection to `l` from `src`: the accepted end and the client end.
fn connect_from(l: &TcpListener, src: Ipv4Addr) -> (TcpStream, TcpStream) {
    let client = dial_from(src, l.local_addr().unwrap());
    let (accepted, _) = l.accept().unwrap();
    (accepted, client)
}

#[test]
fn an_accepted_connection_names_its_peer() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let rules = rules_for(&l);
    let (accepted, _client) = connect_from(&l, Ipv4Addr::new(127, 0, 0, 7));
    let peer = verify_peer(accepted.as_fd(), &rules).unwrap();
    assert_eq!(peer.ip, Ipv4Addr::new(127, 0, 0, 7));
    // Just accepted: the handshake is what it last heard.
    assert!(peer.idle_ms < 1000, "{peer:?}");
}

/// `tcpi_last_data_recv` counts from the last data received, or the handshake: a connection silent
/// past `fresh` is refused, and data from its peer makes it fresh again.
#[test]
fn a_silent_connection_is_refused_until_its_peer_speaks() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let rules = PeerRules {
        fresh: Duration::from_millis(300),
        ..rules_for(&l)
    };
    let vm = Ipv4Addr::new(127, 0, 0, 7);
    let (accepted, mut client) = connect_from(&l, vm);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(
        verify_peer(accepted.as_fd(), &rules),
        Err(NotAPeer::Idle(vm))
    );
    std::io::Write::write_all(&mut client, b"EHLO vm\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let peer = verify_peer(accepted.as_fd(), &rules).unwrap();
    assert!(peer.idle_ms < 300, "{peer:?}");
}

/// A live submission-shaped connection made in another network namespace (where `172.16.0.1`
/// could be anyone's) is refused, though it passes every other check. Needs `CAP_SYS_ADMIN` for
/// `unshare(CLONE_NEWNET)`: root, or unprivileged in a user namespace:
///   unshare -rn <jkbase-control test binary> --ignored another_namespace
#[test]
#[ignore]
fn a_connection_in_another_namespace_is_refused() {
    let (accepted, client, listen) = std::thread::spawn(|| {
        // SAFETY: unshare/socket/ioctl on this thread only; fd closed; ifreq correctly sized.
        unsafe {
            assert_eq!(
                libc::unshare(libc::CLONE_NEWNET),
                0,
                "unshare(CLONE_NEWNET)"
            );
            // A fresh netns has lo DOWN; bring it up (SIOCGIFFLAGS / SIOCSIFFLAGS).
            let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
            let mut req = [0u8; 40];
            req[..2].copy_from_slice(b"lo");
            assert_eq!(
                libc::ioctl(fd, libc::SIOCGIFFLAGS as _, req.as_mut_ptr()),
                0
            );
            let flags = i16::from_ne_bytes([req[16], req[17]]) | libc::IFF_UP as i16;
            req[16..18].copy_from_slice(&flags.to_ne_bytes());
            assert_eq!(
                libc::ioctl(fd, libc::SIOCSIFFLAGS as _, req.as_mut_ptr()),
                0
            );
            libc::close(fd);
        }
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let (accepted, client) = connect_from(&l, Ipv4Addr::new(127, 0, 0, 7));
        (accepted, client, rules_for(&l))
    })
    .join()
    .unwrap();
    // This thread is still in the original namespace: the rules name the other one's listener
    // exactly, so only the namespace check stands between it and an attestation.
    assert_eq!(
        verify_peer(accepted.as_fd(), &listen),
        Err(NotAPeer::OtherNamespace)
    );
    drop(client);
}

/// The checks the server makes itself: each refuses a descriptor a compromised edge could pass.
#[test]
fn anything_but_a_live_accepted_submission_connection_is_refused() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let rules = rules_for(&l);

    // The listener itself.
    assert_eq!(verify_peer(l.as_fd(), &rules), Err(NotAPeer::Listener));
    // A UDP socket, a file.
    let u = UdpSocket::bind("127.0.0.1:0").unwrap();
    assert_eq!(verify_peer(u.as_fd(), &rules), Err(NotAPeer::NotATcpStream));
    let f = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(verify_peer(f.as_fd(), &rules), Err(NotAPeer::NotATcpStream));

    // The client's end of a connection: its local address isn't the listener's.
    let (_accepted, client) = connect_from(&l, Ipv4Addr::new(127, 0, 0, 7));
    assert_eq!(
        verify_peer(client.as_fd(), &rules),
        Err(NotAPeer::WrongLocalAddress)
    );

    // An accepted connection on another listener (another port).
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let (on_other, _c) = connect_from(&other, Ipv4Addr::new(127, 0, 0, 7));
    assert_eq!(
        verify_peer(on_other.as_fd(), &rules),
        Err(NotAPeer::WrongLocalAddress)
    );

    // From the listener's own address (the host itself), or from outside the tenant network.
    let (from_gw, _c) = connect_from(&l, Ipv4Addr::new(127, 0, 0, 1));
    assert_eq!(
        verify_peer(from_gw.as_fd(), &rules),
        Err(NotAPeer::WrongPeer)
    );
    let narrow = PeerRules {
        peers: (Ipv4Addr::new(127, 0, 1, 0), 24),
        ..rules
    };
    let (outside, _c) = connect_from(&l, Ipv4Addr::new(127, 0, 0, 7));
    assert_eq!(
        verify_peer(outside.as_fd(), &narrow),
        Err(NotAPeer::WrongPeer)
    );

    // A connection whose client has gone: CLOSE_WAIT, no longer anyone's.
    let (gone, client) = connect_from(&l, Ipv4Addr::new(127, 0, 0, 7));
    drop(client);
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(
        verify_peer(gone.as_fd(), &rules),
        Err(NotAPeer::NotEstablished)
    );
}

#[test]
fn network_and_broadcast_addresses_are_never_peers() {
    let rules = PeerRules::submission();
    assert!(rules.peer_ok(Ipv4Addr::new(172, 16, 0, 2)));
    assert!(rules.peer_ok(Ipv4Addr::new(172, 16, 0, 254)));
    for bad in [
        Ipv4Addr::new(172, 16, 0, 0),
        Ipv4Addr::new(172, 16, 0, 1),
        Ipv4Addr::new(172, 16, 0, 255),
        Ipv4Addr::new(172, 16, 1, 2),
        Ipv4Addr::new(127, 0, 0, 2),
    ] {
        assert!(!rules.peer_ok(bad), "{bad}");
    }
}

/// `sendmsg` one byte carrying `fds`, as the edge does.
pub(crate) fn send_with_fds(sock: RawFd, op: u8, fds: &[RawFd]) {
    let mut byte = op;
    let mut iov = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    let mut cbuf = [0u64; 16];
    // SAFETY: as in `recv_with_fds`, building the control message with the CMSG macros into a
    // buffer large enough for `fds`.
    unsafe {
        let mut msg: libc::msghdr = zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if !fds.is_empty() {
            let len = std::mem::size_of_val(fds);
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(len as u32) as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(len as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast(), fds.len());
        }
        assert_eq!(libc::sendmsg(sock, &msg, 0), 1);
    }
}

#[test]
fn recv_takes_the_op_and_every_descriptor() {
    let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
    let f = std::fs::File::open("/dev/null").unwrap();
    send_with_fds(a.as_raw_fd(), b'T', &[f.as_raw_fd(), f.as_raw_fd()]);
    let mut fds = Vec::new();
    assert_eq!(recv_with_fds(b.as_raw_fd(), &mut fds).unwrap(), Some(b'T'));
    assert_eq!(fds.len(), 2);
    // Many more than one: all handed to the caller (which closes them where it chooses), none
    // closed by the kernel for want of room.
    let many: Vec<RawFd> = (0..12).map(|_| f.as_raw_fd()).collect();
    send_with_fds(a.as_raw_fd(), b'T', &many);
    let mut fds = Vec::new();
    assert_eq!(recv_with_fds(b.as_raw_fd(), &mut fds).unwrap(), Some(b'T'));
    assert_eq!(fds.len(), 12);
    drop(a);
    assert_eq!(
        recv_with_fds(b.as_raw_fd(), &mut Vec::new()).unwrap(),
        None,
        "EOF"
    );
}

/// When the socket last heard from its peer is read off the monotonic clock with `TCP_INFO`:
/// between a reading taken before and one after, whatever the wall clock says.
#[test]
fn the_arrival_is_on_the_monotonic_clock() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let SocketAddr::V4(listen) = l.local_addr().unwrap() else {
        panic!("v4")
    };
    let rules = PeerRules {
        listen,
        peers: (Ipv4Addr::new(127, 0, 0, 0), 8),
        fresh: FRESH,
    };
    let (accepted, mut client) = connect_from(&l, Ipv4Addr::new(127, 0, 0, 7));
    let before = crate::host_clock::mono_ms();
    std::io::Write::write_all(&mut client, b"EHLO vm\r\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(30));
    let after = crate::host_clock::mono_ms();
    let p = verify_peer(accepted.as_fd(), &rules).unwrap();
    // One jiffy (at most 10 ms) of slack either side.
    assert!(
        p.heard_ms + 10 >= before && p.heard_ms <= after,
        "{before} <= {} <= {after}",
        p.heard_ms
    );
}

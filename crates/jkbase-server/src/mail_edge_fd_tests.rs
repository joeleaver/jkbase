//! A compromised edge passes descriptors whose close lingers (a TCP socket with `SO_LINGER`,
//! unsent data behind a zero window, its own copy closed first) on the policy socket. Read,
//! refused or left unread, none of them may stall the runtime. Every test runs on one thread, so
//! a close on it would show as the whole linger.

use super::*;
use axum::routing::get;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

const LINGER: Duration = Duration::from_secs(3);
/// Any non-root uid: these tests inject the peer's uid, so they hold as root too.
const EDGE: u32 = 4242;

/// A connected TCP pair whose accepted end's close, once it is the last copy, waits out
/// [`LINGER`]: the client never reads, so data sits unsent behind a zero window.
fn lingering(l: &TcpListener) -> (TcpStream, TcpStream) {
    let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let accepted = l.accept().unwrap().0;
    // SAFETY: setsockopt with correctly sized values on sockets we own.
    unsafe {
        let small: libc::c_int = 4096;
        libc::setsockopt(
            client.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const small).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: LINGER.as_secs() as libc::c_int,
        };
        assert_eq!(
            libc::setsockopt(
                accepted.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const linger).cast(),
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            ),
            0
        );
    }
    accepted.set_nonblocking(true).unwrap();
    let chunk = [0u8; 65536];
    let mut w = &accepted;
    while w.write(&chunk).is_ok() {}
    (accepted, client)
}

/// `bytes` with `fds` attached, as a hostile edge sends them (`flags`: `MSG_OOB` or 0).
fn send_with_fds(sock: RawFd, bytes: &[u8], fds: &[RawFd], flags: libc::c_int) -> isize {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut _,
        iov_len: bytes.len(),
    };
    let mut cbuf = [0u64; 8];
    let len = std::mem::size_of_val(fds);
    // SAFETY: an SCM_RIGHTS message built with the CMSG macros into a buffer that fits it.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE(len as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(len as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<RawFd>(), fds.len());
        libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL | flags)
    }
}

/// The hostile edge's move: pass a lingering socket with `bytes`, then close its own copy. The
/// returned client end must stay open (it is the peer that never reads).
fn pass_lingering(sock: RawFd, bytes: &[u8]) -> TcpStream {
    pass_lingering_with(sock, bytes, 0)
}

/// [`pass_lingering`] with `sendmsg` flags (`MSG_OOB`: the descriptor rides the out-of-band byte).
fn pass_lingering_with(sock: RawFd, bytes: &[u8], flags: libc::c_int) -> TcpStream {
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let (accepted, client) = lingering(&tcp);
    assert!(send_with_fds(sock, bytes, &[accepted.as_raw_fd()], flags) > 0);
    drop(accepted);
    client
}

/// The longest the runtime went without running this task while `f` ran.
async fn longest_stall<F: std::future::Future>(f: F) -> (F::Output, Duration) {
    tokio::pin!(f);
    let mut worst = Duration::ZERO;
    let mut last = Instant::now();
    loop {
        tokio::select! {
            out = &mut f => return (out, worst.max(last.elapsed())),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {
                worst = worst.max(last.elapsed());
                last = Instant::now();
            }
        }
    }
}

const PING: &[u8] = b"GET /ping HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n";

fn ping_router() -> Router {
    Router::new().route("/ping", get(|| async { "pong" }))
}

/// An honest edge request, timed, off the runtime.
async fn honest_ping(path: std::path::PathBuf) -> (String, Duration) {
    let (out, stall) = longest_stall(tokio::task::spawn_blocking(move || {
        let start = Instant::now();
        let mut s = std::os::unix::net::UnixStream::connect(path).unwrap();
        s.write_all(PING).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        (out, start.elapsed())
    }))
    .await;
    let (out, took) = out.unwrap();
    assert!(
        stall < Duration::from_secs(1),
        "the runtime stalled {stall:?}"
    );
    (out, took)
}

/// The admitted edge sends a request with a lingering socket attached. Before, hyper's plain read
/// had the kernel close it on the runtime thread, and the next request waited out the linger. Now
/// the read releases it and drops the connection unanswered; the next request is served at once.
#[tokio::test(flavor = "current_thread")]
async fn a_descriptor_passed_with_a_request_stalls_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("edge.sock");
    let listener = UnixListener::bind(&path).unwrap();
    // Queued before the server runs, so it is read on the runtime, not raced.
    let evil = std::os::unix::net::UnixStream::connect(&path).unwrap();
    let _peer = pass_lingering(evil.as_raw_fd(), PING);
    let task = tokio::spawn(serve(listener, EDGE, ping_router(), |_| Some(EDGE)));
    let (out, took) = honest_ping(path).await;
    assert!(out.contains("pong"), "{out:?}");
    assert!(took < LINGER / 3, "the honest request waited {took:?}");
    let evil_out = tokio::task::spawn_blocking(move || {
        let mut out = String::new();
        let _ = (&evil).read_to_string(&mut out);
        out
    })
    .await
    .unwrap();
    assert!(
        !evil_out.contains("pong"),
        "descriptor-bearing request was served: {evil_out:?}"
    );
    task.abort();
}

static SEEN: AtomicUsize = AtomicUsize::new(0);

/// The first peer is refused, every later one is the edge.
fn first_refused(_: &UnixStream) -> Option<u32> {
    (SEEN.fetch_add(1, Ordering::SeqCst) > 0).then_some(EDGE)
}

/// A refused peer is closed unread, a lingering socket still queued on it. Before, that close
/// purged the queue on the runtime thread; now the stream is released off it.
#[tokio::test(flavor = "current_thread")]
async fn a_refused_peer_with_a_descriptor_queued_stalls_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("edge.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let evil = std::os::unix::net::UnixStream::connect(&path).unwrap();
    let _peer = pass_lingering(evil.as_raw_fd(), b"x");
    let task = tokio::spawn(serve(listener, EDGE, ping_router(), first_refused));
    let (out, took) = honest_ping(path).await;
    assert!(out.contains("pong"), "{out:?}");
    assert!(took < LINGER / 3, "the honest request waited {took:?}");
    task.abort();
}

/// The read path on its own: the descriptor comes back as a refusal, and is not closed here.
#[tokio::test(flavor = "current_thread")]
async fn reading_a_passed_descriptor_refuses_without_closing_it_here() {
    use tokio::io::AsyncReadExt;
    let (ours, theirs) = UnixStream::pair().unwrap();
    let _peer = pass_lingering(theirs.as_raw_fd(), b"hello");
    let mut edge = EdgeStream::new(ours).unwrap();
    let start = Instant::now();
    let err = edge.read(&mut [0u8; 64]).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(
        start.elapsed() < LINGER / 3,
        "read took {:?}",
        start.elapsed()
    );
}

/// The close path on its own: a stream dropped with a lingering socket unread in its queue.
#[tokio::test(flavor = "current_thread")]
async fn closing_with_a_descriptor_unread_does_not_wait_on_it() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let _peer = pass_lingering(theirs.as_raw_fd(), b"later");
    let edge = EdgeStream::new(ours).unwrap();
    let start = Instant::now();
    drop(edge);
    assert!(
        start.elapsed() < LINGER / 3,
        "close took {:?}",
        start.elapsed()
    );
}

/// Where the kernel has `SO_PASSRIGHTS` (6.16+), the bound listener's connections refuse
/// descriptors at the sender, before anything reaches us.
#[tokio::test]
async fn bind_refuses_passed_fds_where_the_kernel_can() {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if uid == 0 {
        return; // bind refuses a root edge uid
    }
    let probe = std::os::unix::net::UnixDatagram::unbound().unwrap();
    if !refuse_passed_fds(probe.as_raw_fd()).unwrap() {
        return; // pre-6.16: EdgeStream is the whole defence, covered above
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("edge.sock");
    let listener = bind(&path, uid).unwrap();
    let s = std::os::unix::net::UnixStream::connect(&path).unwrap();
    let devnull = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(
        send_with_fds(s.as_raw_fd(), b"x", &[devnull.as_raw_fd()], 0),
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EPERM)
    );
    drop(listener);
}

/// The attestation socket is asked about a descriptor, so it must get it, whatever the kernel.
#[test]
fn bind_attest_takes_a_passed_fd() {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if uid == 0 {
        return; // bind_attest refuses a root edge uid
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("edge.sock.attest");
    let _listener = bind_attest(&path, uid).unwrap();
    let s = std::os::unix::net::UnixStream::connect(&path).unwrap();
    let devnull = std::fs::File::open("/dev/null").unwrap();
    let sent = send_with_fds(s.as_raw_fd(), b"g", &[devnull.as_raw_fd()], 0);
    assert_eq!(sent, 1, "{}", std::io::Error::last_os_error());
}

/// Whether this kernel takes `MSG_OOB` on a Unix stream (`CONFIG_AF_UNIX_OOB`; Ubuntu's is on).
fn unix_oob_supported() -> bool {
    let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
    // SAFETY: send of one byte from a live buffer on a socket we own.
    unsafe { libc::send(a.as_raw_fd(), b"o".as_ptr().cast(), 1, libc::MSG_OOB) == 1 }
}

/// A descriptor on an out-of-band byte. Without `SO_OOBINLINE` a plain `recvmsg` reaching it
/// frees that skb, and the lingering socket on it, in our thread, delivering no control message:
/// the read waited out the linger. Inline, it is refused like any other.
#[tokio::test(flavor = "current_thread")]
async fn a_descriptor_on_an_out_of_band_byte_is_refused_not_closed_here() {
    use tokio::io::AsyncReadExt;
    if !unix_oob_supported() {
        eprintln!("skip: no MSG_OOB on Unix sockets in this kernel");
        return;
    }
    for lead in [&b""[..], b"x"] {
        let (ours, theirs) = UnixStream::pair().unwrap();
        if !lead.is_empty() {
            // SAFETY: send from a live buffer on a socket we own.
            let n = unsafe { libc::send(theirs.as_raw_fd(), lead.as_ptr().cast(), lead.len(), 0) };
            assert_eq!(n, lead.len() as isize);
        }
        let _peer = pass_lingering_with(theirs.as_raw_fd(), b"o", libc::MSG_OOB);
        let mut edge = EdgeStream::new(ours).unwrap();
        let start = Instant::now();
        let mut buf = [0u8; 64];
        // Bounded: unfixed, the kernel drops the byte silently and the read would wait forever.
        let mut res = tokio::time::timeout(2 * LINGER, edge.read(&mut buf)).await;
        // The ordinary lead byte may come first; the next read must then refuse.
        if matches!(res, Ok(Ok(n)) if n > 0) {
            res = tokio::time::timeout(2 * LINGER, edge.read(&mut buf)).await;
        }
        let took = start.elapsed();
        let res = res.unwrap_or_else(|_| panic!("lead {lead:?}: no refusal after {took:?}"));
        assert_eq!(
            res.map(|_| ()).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied,
            "lead {lead:?}"
        );
        assert!(took < LINGER / 3, "lead {lead:?}: read took {took:?}");
    }
}

//! A hostile edge can pass a socket whose close lingers (unsent data, `SO_LINGER` set, a peer
//! that never reads, its own copy closed first). That close must stall nothing: not the runtime,
//! not a worker, and must not shift the arrival time attestation reads.

use super::*;
use std::os::unix::net::UnixStream;
use std::time::Instant;

const LINGER: Duration = Duration::from_secs(3);

/// An accepted submission connection whose close, once ours is the last copy, waits out
/// [`LINGER`]: its peer never reads, so data sits unsent behind a zero window and the FIN is
/// never acknowledged. Nothing is left unread on it, so the close lingers rather than resets.
fn lingering(l: &TcpListener) -> (TcpStream, TcpStream) {
    lingering_with(l, |_| {})
}

/// [`lingering`], with `first` run on the client end before the accepted end's buffers fill (and
/// its data read off the accepted end, so the close lingers rather than resets).
fn lingering_with(l: &TcpListener, first: impl FnOnce(&mut TcpStream)) -> (TcpStream, TcpStream) {
    let (mut accepted, mut client) = dial(l, VM);
    first(&mut client);
    std::thread::sleep(Duration::from_millis(20));
    accepted.set_nonblocking(true).unwrap();
    let mut sink = [0u8; 256];
    while accepted.read(&mut sink).is_ok_and(|n| n > 0) {}
    accepted.set_nonblocking(false).unwrap();
    // SAFETY: setsockopt with correctly sized values on sockets we own.
    unsafe {
        let small: libc::c_int = 4096;
        let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        libc::setsockopt(
            client.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const small).cast(),
            len,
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

/// How long the runtime went without running this task while `f` ran: the longest gap between
/// 10 ms ticks.
async fn longest_stall<F: std::future::Future>(f: F) -> (F::Output, Duration) {
    tokio::pin!(f);
    let mut worst = Duration::ZERO;
    let mut last = Instant::now();
    loop {
        tokio::select! {
            out = &mut f => return (out, worst),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {
                worst = worst.max(last.elapsed());
                last = Instant::now();
            }
        }
    }
}

/// The edge's move: connect, pass `fd`, close its own copy. The returned stream has the answer.
///
/// Call it before the test's first `await`, on a `current_thread` runtime: the server's task can't
/// have run yet, so the ask waits in the backlog and the server's copy is certain to be the last.
/// Against a running server, a test thread preempted between the pass and its own close can find
/// the server done with the socket already; the test's close is then the final one, and waits out
/// [`LINGER`] itself.
fn pass_and_close(path: &Path, op: u8, fd: TcpStream) -> UnixStream {
    let s = UnixStream::connect(path).unwrap();
    send_with_fds(s.as_raw_fd(), op, &[fd.as_raw_fd()]);
    drop(fd);
    s
}

fn answer(mut s: UnixStream) -> AttestResponse {
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    serde_json::from_slice(&out).unwrap()
}

/// One runtime thread and one worker, as the worst case: before, the server closed each passed
/// socket on its worker, so a few hostile closes pinned every worker for the linger and honest
/// asks waited in the backlog until the edge gave up. Now the closes wait on no thread of ours:
/// every ask, hostile or honest, is answered at once, and the runtime keeps ticking.
#[tokio::test(flavor = "current_thread")]
async fn hostile_pending_closes_do_not_stop_an_honest_attestation() {
    let f = fixture_with(crate::mail::peer::FRESH, 1);
    let (evil, _peers): (Vec<_>, Vec<_>) = (0..4)
        .map(|_| {
            let (sock, peer) = lingering(&f.listener);
            (pass_and_close(&f.attest, ATTEST_TICKET, sock), peer)
        })
        .unzip();
    // Last in the backlog: the one worker reaches it only once done with all four.
    let (honest, _c) = dial(&f.listener, VM);
    let good = UnixStream::connect(&f.attest).unwrap();
    send_with_fds(good.as_raw_fd(), ATTEST_TICKET, &[honest.as_raw_fd()]);
    let start = Instant::now();
    let run = tokio::task::spawn_blocking(move || {
        for s in evil {
            assert!(matches!(answer(s), AttestResponse::Known { .. }));
        }
        (answer(good), start.elapsed())
    });
    let (answers, stall) = longest_stall(run).await;
    let (good, took) = answers.unwrap();
    ticket_of(good);
    assert!(
        took < LINGER / 3,
        "four lingering closes held attestation {took:?}"
    );
    assert!(
        stall < Duration::from_secs(1),
        "the runtime stalled {stall:?}"
    );
}

/// The address's previous holder spoke, then its VM was cut off and the address allocated anew;
/// the edge passes the old socket with a close that lingers well past the slack. The arrival time
/// is read with `TCP_INFO`, before anything the edge can delay: the new holder is not named.
/// (Before, the clock was read after our copy's close, so the linger moved the arrival past the
/// allocation and the new holder got a ticket.)
#[tokio::test(flavor = "current_thread")]
async fn a_lingering_close_cannot_move_old_data_past_a_fresh_allocation() {
    let f = fixture();
    let (sock, mut peer) = lingering_with(&f.listener, |c: &mut TcpStream| {
        c.write_all(b"EHLO vm\r\n").unwrap();
    });
    f.store.remove_vm_allocation("a").unwrap();
    alloc_at(&f.store, "b", VM, stamp(0));
    let asked = pass_and_close(&f.attest, ATTEST_TICKET, sock);
    let start = Instant::now();
    let (answer, took) = tokio::task::spawn_blocking(move || (answer(asked), start.elapsed()))
        .await
        .unwrap();
    assert_eq!(answer, AttestResponse::Unknown);
    assert!(took < LINGER / 3, "{took:?}");
    let _ = peer.flush();
}

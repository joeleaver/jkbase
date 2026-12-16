//! Attestation runs on its own bounded workers, never on the runtime: a hostile edge can pass a
//! socket whose close lingers (unsent data, `SO_LINGER` set, its own copy closed first), and that
//! close must stall only attestation.

use super::*;
use std::time::Instant;

const LINGER: Duration = Duration::from_secs(3);

/// An accepted submission connection whose close, once ours is the last copy, waits out
/// [`LINGER`]: its peer never reads, so data sits unsent behind a zero window and the FIN is
/// never acknowledged. Nothing was received on it, so the close lingers rather than resets.
fn lingering(l: &TcpListener) -> (TcpStream, TcpStream) {
    let (accepted, client) = dial(l, VM);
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

/// The edge's move: pass `fd`, close its own copy at once, then read the answer.
fn pass_and_close(s: &std::os::unix::net::UnixStream, op: u8, fd: TcpStream) {
    send_with_fds(s.as_raw_fd(), op, &[fd.as_raw_fd()]);
    drop(fd);
}

/// One runtime thread, as the worst case: before, the server closed the passed socket on it, and
/// the whole runtime (proxy, API, every tenant) stopped for the linger time. Now only the worker
/// waits; the runtime keeps ticking, and attestation, bounded at one worker here, is what stalls:
/// an honest ask behind the lingering one waits for the worker (in the listen backlog, where the
/// edge's own deadline answers it) rather than piling up.
#[tokio::test(flavor = "current_thread")]
async fn a_lingering_close_stalls_attestation_not_the_runtime() {
    let f = fixture_with(crate::mail::peer::FRESH, 1);
    let (hostile, _peer) = lingering(&f.listener);
    let (honest, _c) = dial(&f.listener, VM);
    let (path, honest_fd) = (f.attest.clone(), honest.as_raw_fd());
    let run = tokio::task::spawn_blocking(move || {
        let connect = || std::os::unix::net::UnixStream::connect(&path).unwrap();
        // Hold the one worker (it waits for our request) so the hostile connection is still in
        // the backlog when the edge closes its copy: the server's copy is then the last.
        let holder = connect();
        let evil = connect();
        pass_and_close(&evil, ATTEST_TICKET, hostile);
        let good = connect();
        send_with_fds(good.as_raw_fd(), ATTEST_TICKET, &[honest_fd]);
        std::thread::sleep(Duration::from_millis(100));
        let start = Instant::now();
        drop(holder);
        let read = |mut s: std::os::unix::net::UnixStream| {
            let mut out = Vec::new();
            s.read_to_end(&mut out).unwrap();
            (
                serde_json::from_slice::<AttestResponse>(&out).unwrap(),
                start.elapsed(),
            )
        };
        (read(evil), read(good))
    });
    let (answers, stall) = longest_stall(run).await;
    let ((evil, evil_at), (good, good_at)) = answers.unwrap();
    // The close really lingered (the server answers after closing its copy).
    assert!(
        evil_at >= LINGER - Duration::from_millis(500),
        "{evil_at:?}"
    );
    assert!(matches!(evil, AttestResponse::Known { .. }), "{evil:?}");
    // The honest ask waited for the one worker, then was served.
    assert!(good_at >= evil_at, "{good_at:?} < {evil_at:?}");
    ticket_of(good);
    assert!(
        stall < Duration::from_secs(1),
        "the runtime stalled {stall:?}"
    );
}

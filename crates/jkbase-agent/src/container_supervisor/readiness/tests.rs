use super::*;
use crate::container_supervisor::test_support::{alive_child, free_port};
use tokio::net::TcpListener;
use tokio::process::Command;

#[tokio::test]
async fn a_late_binder_is_waited_for_and_becomes_ready() {
    let port = free_port().await;
    let child = alive_child();
    let r = Readiness::track("app", port, child.id(), Duration::from_secs(10));
    assert_eq!(r.phase(), Phase::Starting);
    let bind = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        TcpListener::bind(("127.0.0.1", port)).await.unwrap()
    });
    let t0 = std::time::Instant::now();
    assert_eq!(r.settled().await.phase, Phase::Ready);
    let waited = t0.elapsed();
    assert!(
        waited >= Duration::from_millis(350),
        "returned before the bind: {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(2),
        "slow to notice the bind: {waited:?}"
    );
    drop(bind.await.unwrap());
}

#[tokio::test]
async fn a_server_that_never_binds_times_out_at_the_window_then_stops_waiting() {
    let port = free_port().await;
    let child = alive_child();
    let window = Duration::from_millis(300);
    let t0 = std::time::Instant::now(); // before the window starts, so never less than all of it
    let r = Readiness::track("app", port, child.id(), window);
    assert_eq!(r.settled().await.phase, Phase::StartTimedOut);
    let waited = t0.elapsed();
    assert!(
        waited >= window && waited < Duration::from_secs(2),
        "{waited:?}"
    );
    // Past the window nobody waits any more.
    let t1 = std::time::Instant::now();
    assert_eq!(r.settled().await.phase, Phase::StartTimedOut);
    assert!(t1.elapsed() < Duration::from_millis(50));
}

#[tokio::test]
async fn an_exiting_process_releases_waiters_at_once() {
    let port = free_port().await;
    let child = Command::new("sh")
        .args(["-c", "sleep 0.2; exit 3"])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // A long window: only the pidfd can end the wait early.
    let r = Readiness::track("app", port, child.id(), Duration::from_secs(20));
    let t0 = std::time::Instant::now();
    assert_eq!(r.settled().await.phase, Phase::Exited);
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    drop(child);
}

#[tokio::test]
async fn an_already_listening_server_is_ready_promptly() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let child = alive_child();
    let r = Readiness::track("app", port, child.id(), Duration::from_secs(10));
    let t0 = std::time::Instant::now();
    assert_eq!(r.settled().await.phase, Phase::Ready);
    assert!(t0.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn phases_only_move_forward() {
    let port = free_port().await;
    let child = alive_child();
    let r = Readiness::track("app", port, child.id(), Duration::from_millis(100));
    assert_eq!(r.settled().await.phase, Phase::StartTimedOut);
    // A late binder seen after the window is still promoted.
    r.mark_ready();
    assert_eq!(r.phase(), Phase::Ready);
    // Ready never goes back to a starting state; only a reap moves it on.
    transition(&r.inner.tx, None, Phase::StartTimedOut);
    transition(&r.inner.tx, None, Phase::Starting);
    assert_eq!(r.phase(), Phase::Ready);
    r.mark_exited();
    assert_eq!(r.phase(), Phase::Exited);
    // Exited lasts until the next turn, of which nothing learnt before says anything.
    r.mark_ready();
    assert_eq!(r.phase(), Phase::Exited);
    let before = r.settled().await;
    r.next("app", port, None, Duration::from_secs(10));
    r.connected(before);
    assert_eq!(r.phase(), Phase::Starting);
}

/// 200 requests parked on one starting server cost exactly one probe: the app sees a single
/// probe connection, not one per waiter.
#[tokio::test]
async fn many_waiters_share_one_probe_and_all_see_the_bind() {
    let port = free_port().await;
    let child = alive_child();
    let r = Readiness::track("app", port, child.id(), Duration::from_secs(10));
    let waiters: Vec<_> = (0..200)
        .map(|_| {
            let r = r.clone();
            tokio::spawn(async move { r.settled().await.phase })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let l = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    for w in waiters {
        assert_eq!(w.await.unwrap(), Phase::Ready);
    }
    // Count what reached the listener: the one probe connection, and nothing else.
    let mut accepted = 0;
    while let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(300), l.accept()).await {
        accepted += 1;
    }
    assert_eq!(accepted, 1, "waiters must not connect-poll on their own");
}

#[tokio::test]
async fn the_probe_ends_when_its_handle_is_dropped() {
    let port = free_port().await;
    let child = alive_child();
    let (r, task) = Readiness::start("app", port, child.id(), Duration::from_secs(30));
    drop(r);
    // The probe holds only a Weak: it must exit within a few ticks, not poll out its 30 s window.
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("probe task still running after its handle was dropped")
        .unwrap();
}

/// Every proxied request calls `settled` then `connected`, so overlapping requests interleave the
/// two on different workers. `settled` once held a read lock on the channel while taking it again:
/// a `connected` queued in between blocked both workers for good, and the agent stopped answering.
///
/// Not `#[tokio::test]`: a regression blocks the runtime's own threads, so the time limit is kept by
/// this (non-runtime) thread, and the runtime is shut down without joining them.
#[test]
fn overlapping_requests_never_deadlock_the_runtime() {
    const WORKERS: usize = 4;
    const ROUNDS: usize = 50_000;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKERS)
        .enable_all()
        .build()
        .unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    rt.spawn(async move {
        // No process and no listener: ready by hand, so the probe ends at its next look.
        let r = Readiness::track("app", 0, None, Duration::from_secs(60));
        r.mark_ready();
        for _ in 0..WORKERS {
            let (r, done) = (r.clone(), done.clone());
            tokio::spawn(async move {
                for _ in 0..ROUNDS {
                    let seen = r.settled().await;
                    assert_eq!(seen.phase, Phase::Ready);
                    r.connected(seen);
                }
                done.send(()).unwrap();
            });
        }
    });
    // Well under a second when healthy; one limit for all of them.
    let limit = std::time::Instant::now() + Duration::from_secs(20);
    let ended = (0..WORKERS)
        .take_while(|_| {
            let left = limit.saturating_duration_since(std::time::Instant::now());
            finished.recv_timeout(left).is_ok()
        })
        .count();
    rt.shutdown_background();
    assert_eq!(
        ended, WORKERS,
        "requests never finished: workers deadlocked, unless a task's own panic is printed above"
    );
}

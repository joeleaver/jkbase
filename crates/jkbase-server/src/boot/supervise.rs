//! Supervised background loops. A loop spawned with its handle dropped dies silently on a panic,
//! and nothing notices until the work it does (publishing DNS, provisioning, GC) is missed. These
//! run each loop in its own task, log a panic or an early return loudly, and start it again after
//! a backoff, so one bad pass costs a pass, not the loop.
//!
//! [`supervise_until`] is the same for a loop that ends on a stop token (the slow tier's passes):
//! a loop that returns once `stop` is cancelled has ended cleanly and is not restarted, and a
//! [`LoopHealth`] says whether the loop is running and how often it had to be restarted, for the
//! operator's status page.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// First restart delay; doubled per consecutive failure up to [`MAX_BACKOFF`].
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// A run that lasted this long resets the backoff: it was healthy, the failure is new.
const HEALTHY_RUN: Duration = Duration::from_secs(10 * 60);

/// Whether a supervised loop is running, and how many times it was restarted (process-lifetime).
#[derive(Debug, Default)]
pub(crate) struct LoopHealth {
    alive: AtomicBool,
    restarts: AtomicU64,
}

impl LoopHealth {
    pub(crate) fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    pub(crate) fn restarts(&self) -> u64 {
        self.restarts.load(Ordering::Relaxed)
    }
}

/// Run `make()` forever under `name`: restart it (after a backoff) whenever it panics or returns.
/// The loops supervised never return on their own, so a return is logged as loudly as a panic.
pub(crate) fn spawn_supervised<F, Fut>(name: &'static str, make: F) -> tokio::task::JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(supervise_until(
        name,
        CancellationToken::new(),
        Arc::default(),
        make,
    ))
}

/// Run `make()` under `name` until `stop`: restarted (after a backoff) whenever it panics, or
/// returns while `stop` isn't cancelled; ended once it returns (or panics) after `stop`, or when
/// `stop` cancels a backoff. `health` follows it. Aborting this future aborts the loop too.
pub(crate) async fn supervise_until<F, Fut>(
    name: &'static str,
    stop: CancellationToken,
    health: Arc<LoopHealth>,
    make: F,
) where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = tokio::time::Instant::now();
        health.alive.store(true, Ordering::Relaxed);
        let mut run = AbortOnDrop(tokio::spawn(make()));
        let res = (&mut run.0).await;
        health.alive.store(false, Ordering::Relaxed);
        match res {
            Ok(()) if stop.is_cancelled() => return,
            Ok(()) => tracing::error!(task = name, retry_in = ?backoff,
                "background loop returned; restarting"),
            Err(e) if e.is_panic() => {
                let p = e.into_panic();
                let msg = p
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "(non-string panic)".into());
                if stop.is_cancelled() {
                    tracing::error!(task = name, panic = %msg,
                        "background loop PANICKED while stopping; not restarted");
                    return;
                }
                tracing::error!(task = name, panic = %msg, retry_in = ?backoff,
                    "background loop PANICKED; restarting");
            }
            // Cancelled: the runtime is shutting down.
            Err(_) => return,
        }
        health.restarts.fetch_add(1, Ordering::Relaxed);
        if started.elapsed() >= HEALTHY_RUN {
            backoff = MIN_BACKOFF;
        }
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// The loop's own task, aborted with its supervisor (a `JoinSet` dropped at shutdown must not
/// leave the loop running detached).
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A loop that panics is started again (with growing delays), and keeps running once healthy.
    #[tokio::test(start_paused = true)]
    async fn a_panicking_loop_is_restarted_with_backoff() {
        let runs = Arc::new(AtomicU32::new(0));
        let r = runs.clone();
        let h = spawn_supervised("test", move || {
            let r = r.clone();
            async move {
                if r.fetch_add(1, Ordering::SeqCst) < 3 {
                    panic!("boom");
                }
                std::future::pending::<()>().await
            }
        });
        // Restarts after 1 s, 2 s, 4 s: by 6.5 s three have happened, by 8 s the fourth run.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 3);
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(runs.load(Ordering::SeqCst), 4);
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            4,
            "a healthy loop is left alone"
        );
        assert!(!h.is_finished());
        h.abort();
    }

    /// Under a stop token: a panic or an early return restarts the loop and is counted, a
    /// return after `stop` ends it, and `stop` ends a backoff at once.
    #[tokio::test(start_paused = true)]
    async fn a_stoppable_loop_is_restarted_counted_and_stopped() {
        let stop = CancellationToken::new();
        let health = Arc::new(LoopHealth::default());
        let runs = Arc::new(AtomicU32::new(0));
        let (r, s) = (runs.clone(), stop.clone());
        let h = tokio::spawn(supervise_until(
            "t",
            stop.clone(),
            health.clone(),
            move || {
                let (r, s) = (r.clone(), s.clone());
                async move {
                    match r.fetch_add(1, Ordering::SeqCst) {
                        0 => panic!("boom"),
                        1 => {} // returned on its own: as bad as a panic
                        _ => s.cancelled().await,
                    }
                }
            },
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!((runs.load(Ordering::SeqCst), health.restarts()), (1, 1));
        assert!(!health.alive(), "backing off");
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!((runs.load(Ordering::SeqCst), health.restarts()), (3, 2));
        assert!(health.alive());
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(1), h)
            .await
            .expect("a loop that returns on stop ends its supervisor")
            .unwrap();
        assert!(!health.alive());
        assert_eq!(health.restarts(), 2, "a clean stop is not a restart");

        // Stop during a backoff: ended at once, not after it.
        let stop = CancellationToken::new();
        let health = Arc::new(LoopHealth::default());
        let h = tokio::spawn(supervise_until(
            "t",
            stop.clone(),
            health.clone(),
            || async { panic!("always") },
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(health.restarts(), 1);
        stop.cancel();
        tokio::time::timeout(Duration::from_millis(10), h)
            .await
            .expect("stop ends a backoff")
            .unwrap();
    }

    /// Aborting the supervisor (a `JoinSet` dropped) aborts the loop's own task too.
    #[tokio::test]
    async fn aborting_the_supervisor_aborts_the_loop() {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
        let h = tokio::spawn(supervise_until(
            "t",
            CancellationToken::new(),
            Arc::default(),
            move || {
                let tx = tx.clone();
                async move {
                    let _held = tx;
                    std::future::pending::<()>().await
                }
            },
        ));
        tokio::task::yield_now().await;
        h.abort();
        // Every sender gone (the loop's dropped with its task): the channel closes.
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the loop's task was aborted");
    }
}

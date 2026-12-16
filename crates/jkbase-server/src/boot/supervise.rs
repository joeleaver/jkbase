//! Supervised background loops. A loop spawned with its handle dropped dies silently on a panic,
//! and nothing notices until the work it does (publishing DNS, provisioning, GC) is missed. These
//! run each loop in its own task, log a panic or an early return loudly, and start it again after
//! a backoff, so one bad pass costs a pass, not the loop.

use std::future::Future;
use std::time::Duration;

/// First restart delay; doubled per consecutive failure up to [`MAX_BACKOFF`].
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// A run that lasted this long resets the backoff: it was healthy, the failure is new.
const HEALTHY_RUN: Duration = Duration::from_secs(10 * 60);

/// Run `make()` forever under `name`: restart it (after a backoff) whenever it panics or returns.
/// The loops supervised never return on their own, so a return is logged as loudly as a panic.
pub(crate) fn spawn_supervised<F, Fut>(name: &'static str, make: F) -> tokio::task::JoinHandle<()>
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(supervise(name, make))
}

async fn supervise<F, Fut>(name: &'static str, make: F)
where
    F: Fn() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = tokio::time::Instant::now();
        match tokio::spawn(make()).await {
            Ok(()) => tracing::error!(task = name, "background loop returned; restarting"),
            Err(e) if e.is_panic() => {
                let p = e.into_panic();
                let msg = p
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "(non-string panic)".into());
                tracing::error!(task = name, panic = %msg, retry_in = ?backoff,
                    "background loop PANICKED; restarting");
            }
            // Cancelled: the runtime is shutting down.
            Err(_) => return,
        }
        if started.elapsed() >= HEALTHY_RUN {
            backoff = MIN_BACKOFF;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(MAX_BACKOFF);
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
}

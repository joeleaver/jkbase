//! Idle disk priority for the mover's reads (design: "The mover and cache run at idle disk
//! priority"). A bulk read queued ahead of a tenant's read holds it up, and the mover is never urgent.
//!
//! **On a thread and a runtime of its own.** The class is the thread's, and a thread inherits it from
//! the one that spawns it. The source is read through `tokio::fs`, on whichever pool thread of the
//! runtime takes the read: from a thread of the server's own pool lowered for the while, those reads
//! would mostly go to threads that aren't, and a pool thread spawned meanwhile would stay idle for
//! good, serving tenants' requests. Here every read is on this runtime's pool, which is gone after.
//!
//! Limits, known: under mq-deadline the class orders only what is queued, not what the disk already
//! has. Best effort: a refusal is logged and the work goes on at normal priority.

use anyhow::{Context, Result};
use jkbase_pace::priority;
use std::io;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;

/// Run the blocking `f` in the idle I/O class, on a pool thread of a runtime of its own. It runs to its
/// end even if the caller goes away. A panic in it is an error here.
pub(crate) async fn on_idle_thread<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let (tx, rx) = oneshot::channel();
    let run = move || -> Result<T> {
        if let Err(e) = priority::idle_io_for_this_thread() {
            tracing::debug!(error = %e, "idle I/O refused; the mover reads at normal priority");
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            // `f`'s, and one for what it reads.
            .max_blocking_threads(2)
            .build()
            .context("its runtime")?;
        Ok(rt.block_on(async { spawn_blocking(f).await })?)
    };
    std::thread::Builder::new()
        .name("slow-tier-seal".into())
        .spawn(move || {
            let _ = tx.send(run()); // a caller that went away wants none
        })
        .context("its thread")?;
    rx.await.context("its thread ended early")?
}

/// From inside [`on_idle_thread`]'s `f`, with no read under way: it and its reads go on in the normal
/// class. That is this thread and the pool's one other; one started later inherits it from this one.
pub(super) fn no_longer_idle() -> io::Result<()> {
    let raise = || {
        if let Err(e) = priority::normal_io_for_this_thread() {
            tracing::debug!(error = %e, "normal I/O refused; the mover's reads stay idle");
        }
    };
    raise();
    let other = spawn_blocking(raise);
    Handle::current().block_on(other).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `f` has others do is idle too, and no thread of the caller's pool ever is.
    #[tokio::test]
    async fn its_reads_are_idle_and_the_callers_pool_is_not() {
        let seen = on_idle_thread(|| {
            let read = Handle::current().block_on(spawn_blocking(priority::io_is_idle));
            (priority::io_is_idle(), read.unwrap())
        });
        assert_eq!(seen.await.unwrap(), (true, true));
        assert!(!spawn_blocking(priority::io_is_idle).await.unwrap());
        assert!(!priority::io_is_idle());
    }

    #[tokio::test]
    async fn once_no_longer_idle_neither_are_its_reads() {
        let seen = on_idle_thread(|| {
            let read = || Handle::current().block_on(spawn_blocking(priority::io_is_idle));
            let before = read().unwrap();
            no_longer_idle().unwrap();
            (before, priority::io_is_idle(), read().unwrap())
        });
        assert_eq!(seen.await.unwrap(), (true, false, false));
    }
}

//! Work that waits for the disk, or for a lock whose holder does, on a runtime that serves visitors.
//!
//! **A worker that waits stops them all.** Of a multi-threaded runtime's workers one at a time watches
//! the network and the clock, and it stops watching when it has a task to run. Tokio wakes another to
//! take over only when there is more to do than that one task. So a timer's task that then commits to
//! a disk leaves nobody who accepts a connection, however many workers sleep: every site stood still
//! for as long as the minute's usage took to write.

use tokio::runtime::{Handle, RuntimeFlavor};

/// Run `f`, which may block, where the caller stands. On a worker of a multi-threaded runtime the
/// worker's other work goes to another thread first; anywhere else `f` just runs, a blocking-pool
/// thread or a runtime of one thread included, whose owner chose to block it.
///
/// For calls that a plain function makes, a store's above all: they needn't know who calls them.
/// Whole jobs belong in `spawn_blocking`. Only the runtime goes on: what else the calling task
/// polls (`join!`, `select!`) waits for `f`, and so does whoever wants a lock that the task holds.
pub fn off_the_runtime<R>(f: impl FnOnce() -> R) -> R {
    match Handle::try_current() {
        Ok(rt) if rt.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// What a visitor waits for while a timer's task blocks. With one worker it is always the one
    /// that watches the network.
    #[test]
    fn a_blocked_task_stops_nobody_else() {
        const BLOCKED: Duration = Duration::from_secs(1);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (begins, begun) = tokio::sync::oneshot::channel();
            let blocks = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                begins.send(Instant::now()).unwrap();
                off_the_runtime(|| std::thread::sleep(BLOCKED));
            });
            let visitor = tokio::spawn(async move {
                let begun = begun.await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
                begun.elapsed()
            });
            assert!(visitor.await.unwrap() < BLOCKED / 2);
            blocks.await.unwrap();
        });
    }

    #[tokio::test]
    async fn it_runs_wherever_it_is_called() {
        assert_eq!(off_the_runtime(|| 1), 1, "a runtime of one thread");
        let elsewhere = std::thread::spawn(|| off_the_runtime(|| 2));
        assert_eq!(elsewhere.join().unwrap(), 2, "no runtime");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_may_be_nested_and_in_the_blocking_pool() {
        assert_eq!(off_the_runtime(|| off_the_runtime(|| 1)), 1);
        let pool = tokio::task::spawn_blocking(|| off_the_runtime(|| 2));
        assert_eq!(pool.await.unwrap(), 2);
    }
}

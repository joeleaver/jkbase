//! Work that hangs if the host's disk does, on threads of its own. Not on the runtime's workers, and not on
//! its blocking threads either: they are everybody's, and the runtime's end waits for them.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// What is being done, by name. Each at most once, so whatever hangs costs one thread.
#[derive(Clone, Default)]
pub(super) struct Aside(Arc<Mutex<HashSet<String>>>);

/// Why there is no result.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NotDone {
    /// An earlier one of this name still goes on, so this one wasn't begun.
    Taken,
    /// It goes on.
    Late,
    /// It panicked, or got no thread.
    Lost,
}

struct Busy {
    all: Aside,
    name: String,
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.all.names().remove(&self.name);
    }
}

impl Aside {
    fn names(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// [`try_run`](Self::try_run), for whom it's all the same why there is no result.
    pub(super) async fn run<T: Send + 'static>(
        &self,
        name: String,
        wait: Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        self.try_run(name, wait, work).await.ok()
    }

    pub(super) async fn try_run<T: Send + 'static>(
        &self,
        name: String,
        wait: Duration,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, NotDone> {
        if !self.names().insert(name.clone()) {
            return Err(NotDone::Taken);
        }
        let busy = Busy {
            all: self.clone(),
            name,
        };
        let (tell, told) = tokio::sync::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("disk-health".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let busy = busy;
                let done = work();
                // First, so that whoever hears of it can ask again.
                drop(busy);
                let _ = tell.send(done);
            });
        spawned.map_err(|_| NotDone::Lost)?;
        match tokio::time::timeout(wait, told).await {
            Ok(done) => done.map_err(|_| NotDone::Lost),
            Err(_) => Err(NotDone::Late),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    const SHORT: Duration = Duration::from_millis(50);
    const LONG: Duration = Duration::from_secs(20);

    #[tokio::test]
    async fn what_hangs_holds_up_nobody_and_isnt_begun_twice() {
        let aside = Aside::default();
        let (go, wait) = channel::<()>();
        let hangs = aside.run("a".into(), SHORT, move || wait.recv());
        assert!(hangs.await.is_none());
        let again = aside.run("a".into(), LONG, || 2);
        assert!(again.await.is_none(), "begun beside the first");
        assert_eq!(aside.run("b".into(), LONG, || 1).await, Some(1));
        go.send(()).unwrap();
        let began = std::time::Instant::now();
        while aside.run("a".into(), LONG, || 2).await != Some(2) {
            assert!(began.elapsed() < LONG, "it is over, but its name is taken");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn after_a_panic_the_name_is_free() {
        let aside = Aside::default();
        let panics = aside.run("a".into(), LONG, || panic!("the test's"));
        assert_eq!(panics.await, None::<()>);
        assert_eq!(aside.run("a".into(), LONG, || 1).await, Some(1));
    }

    /// As the server's: its end waits for the runtime's blocking threads.
    #[test]
    fn the_runtimes_end_doesnt_wait_for_what_hangs() {
        let (go, wait) = channel::<()>();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let hangs = Aside::default();
        rt.block_on(hangs.run("a".into(), SHORT, move || wait.recv()));
        let (ended, end) = channel();
        std::thread::spawn(move || {
            drop(rt);
            ended.send(()).unwrap();
        });
        assert!(end.recv_timeout(LONG).is_ok(), "it waits");
        drop(go);
    }
}

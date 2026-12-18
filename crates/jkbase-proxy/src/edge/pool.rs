//! The edge's own blocking pool (design, "Reading without stalling"): every tenant file the
//! edge opens or reads from disk is read on these threads, never on tokio's shared blocking
//! pool, so a slow disk can't hold up the API, the proxy's other work, or anything else that
//! blocks.
//!
//! Jobs are dispatched round-robin across PROJECTS, not first come first served: each project
//! has its own queue (at most `ProjectLimits::reads` deep, see [`super::limits`]) and a free
//! thread takes the next project's head job in turn. One tenant's backlog therefore never
//! queues ahead of another's: a visitor of a quiet project waits behind at most one job per
//! busy project, as blk-throttle's per-cgroup round robin does for builds (#155). The thread
//! count bounds the edge's whole disk queue depth.

use super::limits::ReadPermit;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use tokio::sync::oneshot;

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queues {
    /// Waiting jobs per project; a project is present only while it has some.
    jobs: HashMap<String, VecDeque<Job>>,
    /// Projects with waiting jobs, in turn order.
    turn: VecDeque<String>,
    closed: bool,
}

impl Queues {
    fn push(&mut self, project: &str, job: Job) {
        match self.jobs.get_mut(project) {
            Some(queue) => queue.push_back(job),
            None => {
                self.jobs.insert(project.to_string(), VecDeque::from([job]));
                self.turn.push_back(project.to_string());
            }
        }
    }

    /// The next job in turn: the head job of the project whose turn it is. That project goes to
    /// the back of the line if it still has jobs waiting.
    fn next(&mut self) -> Option<Job> {
        let project = self.turn.pop_front()?;
        let queue = self
            .jobs
            .get_mut(&project)
            .expect("a project in turn has jobs");
        let job = queue
            .pop_front()
            .expect("a project's queue is never left empty");
        if queue.is_empty() {
            self.jobs.remove(&project);
        } else {
            self.turn.push_back(project);
        }
        Some(job)
    }
}

struct Shared {
    queues: Mutex<Queues>,
    ready: Condvar,
}

/// A fixed set of threads running blocking file work, fairly across projects.
pub(crate) struct ReadPool {
    shared: Arc<Shared>,
}

impl ReadPool {
    pub(crate) fn new(threads: usize) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            queues: Mutex::new(Queues::default()),
            ready: Condvar::new(),
        });
        for i in 0..threads.max(1) {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name(format!("edge-read-{i}"))
                .spawn(move || work(&shared))?;
        }
        Ok(Self { shared })
    }

    /// Run `f` on the pool in `project`'s turn; `None` if the job panicked.
    ///
    /// The job owns `slot`, the project's queue slot, and frees it only when it has run: a
    /// caller that goes away (a visitor who disconnects) can't free its slot while its job
    /// still waits, so a project's queue stays within its cap however often its callers give up.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        project: &str,
        slot: ReadPermit,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        let job: Job = Box::new(move || {
            let out = f();
            drop(slot);
            // The caller may have gone; its answer is then simply dropped.
            let _ = tx.send(out);
        });
        self.lock().push(project, job);
        self.shared.ready.notify_one();
        rx.await.ok()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queues> {
        self.shared
            .queues
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for ReadPool {
    /// The threads finish what is queued and exit.
    fn drop(&mut self) {
        self.lock().closed = true;
        self.shared.ready.notify_all();
    }
}

fn work(shared: &Shared) {
    loop {
        let job = {
            let mut q = shared.queues.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if let Some(job) = q.next() {
                    break job;
                }
                if q.closed {
                    return;
                }
                q = shared.ready.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
        };
        // A panicking job drops its answer sender (the caller sees `None`); the thread lives on.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edge::limits::{ReadLimits, ReadLimitsConfig};

    #[test]
    fn turns_rotate_across_projects() {
        let mut q = Queues::default();
        let order = Arc::new(Mutex::new(Vec::new()));
        // "a" queues three jobs before "b" queues one: b's must not wait behind all of a's.
        for (project, n) in [("a", 1), ("a", 2), ("a", 3), ("b", 1)] {
            let order = order.clone();
            let job: Job = Box::new(move || order.lock().unwrap().push(format!("{project}{n}")));
            q.push(project, job);
        }
        while let Some(job) = q.next() {
            job();
        }
        assert_eq!(*order.lock().unwrap(), ["a1", "b1", "a2", "a3"]);
        assert!(q.jobs.is_empty() && q.turn.is_empty());
    }

    #[tokio::test]
    async fn runs_and_survives_a_panic() {
        let limits = ReadLimits::new(ReadLimitsConfig::default());
        let (p, q) = (limits.project("p"), limits.project("q"));
        let pool = ReadPool::new(1).unwrap();
        assert_eq!(
            pool.run("p", p.try_read().unwrap(), || 2 + 2).await,
            Some(4)
        );
        let panics = pool.run("p", p.try_read().unwrap(), || -> u8 {
            panic!("hostile bytes")
        });
        assert_eq!(panics.await, None);
        assert_eq!(
            pool.run("q", q.try_read().unwrap(), || "still up").await,
            Some("still up")
        );
    }

    #[tokio::test]
    async fn a_caller_that_goes_keeps_its_slot_until_the_job_has_run() {
        let limits = ReadLimits::new(ReadLimitsConfig {
            reads_per_project: 1,
            ..ReadLimitsConfig::default()
        });
        let p = limits.project("p");
        let pool = ReadPool::new(1).unwrap();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (ran_tx, ran_rx) = std::sync::mpsc::channel::<()>();
        // Polled once (so it is queued), then dropped: the visitor went.
        let mut call = Box::pin(pool.run("p", p.try_read().unwrap(), move || {
            go_rx.recv().unwrap();
            ran_tx.send(()).unwrap();
        }));
        assert!(futures_poll_once(call.as_mut()).await.is_none());
        drop(call);
        assert!(
            p.try_read().is_none(),
            "the queued job still holds the slot"
        );
        go_tx.send(()).unwrap();
        ran_rx.recv().unwrap();
        for _ in 0..100 {
            if p.try_read().is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the slot never came back after the job ran");
    }

    async fn futures_poll_once<F: std::future::Future + Unpin>(f: F) -> Option<F::Output> {
        let mut f = f;
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(match std::pin::Pin::new(&mut f).poll(cx) {
                std::task::Poll::Ready(v) => Some(v),
                std::task::Poll::Pending => None,
            })
        })
        .await
    }
}

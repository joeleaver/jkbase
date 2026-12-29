//! Read limits for the edge (design, "Reading without stalling"; card 1d). Before the edge
//! answers anything itself, no tenant may take more than its share of the host's disk or of
//! the edge's capacity:
//!
//! - **Bodies.** A permit per response body, server-wide and per project, held for the body's
//!   whole life (until the last byte is sent or the visitor goes), not just while resolving.
//!   A request finding none free goes to the VM, which is always a correct answer.
//!   A visitor that doesn't take what it asked for doesn't keep one for good
//!   ([`super::visitor`]), and what each holds in memory is bounded ([`super::room`]).
//! - **Queue depth.** At most [`ReadLimitsConfig::reads_per_project`] of a project's opens and
//!   reads are queued or running on the edge's own pool ([`super::pool`]) at once, and the pool
//!   takes projects in turn. One tenant can't fill the pool, and can't make the disk queue it
//!   ahead of everyone else.
//! - **Disk budget.** What the disk reads for a project is charged to a per-project byte and
//!   operation budget, the edge's equivalent of `io.max`: host-side reads aren't under any VM's
//!   cgroup, so without this a flood of distinct large files would reach the hard disks at
//!   whatever rate the visitors ask. Charges are measured where the read happens
//!   ([`super::disk`]); reads the page cache already holds are free, so a popular site isn't
//!   slowed by its own success. A project over budget waits (its own bodies slow down); nobody
//!   else does.
//!
//! The per-project state is kept only while it matters: an entry nothing holds and whose budget
//! has refilled is the same as a fresh one, so it is dropped.

use super::room::{Memory, Room};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// The edge's read limits. Every field bounds something a hostile tenant could otherwise take
/// from the others.
#[derive(Clone, Debug)]
pub struct ReadLimitsConfig {
    /// Threads reading tenant files: the edge's whole disk queue depth.
    pub threads: usize,
    /// Response bodies the edge has open at once, all projects together.
    pub max_bodies: usize,
    /// Response bodies open at once for one project.
    pub bodies_per_project: usize,
    /// One project's opens and reads queued or running on the pool at once.
    pub reads_per_project: usize,
    /// Per project: bytes a second it may read from disk (page-cache misses). 0: unlimited.
    pub project_read_bps: u64,
    /// Per project: reads a second that miss the page cache. 0: unlimited.
    pub project_read_iops: u64,
    /// Memory for chunks of files past the first 16 KiB of each, all projects together.
    pub chunk_memory: usize,
    /// The most of `chunk_memory` one project may hold, which shrinks as that fills.
    pub chunk_memory_per_project: usize,
    /// While a visitor keeps an edge answer waiting, it must take `visitor_min_bytes` in every
    /// `visitor_window`, or its connection is closed.
    pub visitor_window: Duration,
    pub visitor_min_bytes: u64,
}

impl Default for ReadLimitsConfig {
    /// Sized for prod's two-disk RAID1 of hard disks: one project's misses take about a disk's
    /// worth of operations at most, and every project gets its turn on the pool.
    fn default() -> Self {
        Self {
            threads: 16,
            max_bodies: 8192,
            bodies_per_project: 512,
            reads_per_project: 4,
            project_read_bps: 32 * 1024 * 1024,
            project_read_iops: 128,
            chunk_memory: 128 * 1024 * 1024,
            chunk_memory_per_project: 16 * 1024 * 1024,
            // About 1 KiB a second: a tenth of what the slowest mobile connections do.
            visitor_window: Duration::from_secs(60),
            visitor_min_bytes: 64 * 1024,
        }
    }
}

/// A token bucket of bytes and operations, refilled continuously, holding at most one second's
/// worth. A reader first waits, debiting nothing, until the balance is out of debt; then its
/// read runs, and what the disk read for it is debited (possibly into debt) when it has
/// ([`super::disk::charged`]). A reader that gives up while waiting costs nothing; one that
/// gives up later has already queued its read, which still runs and pays. The debt past zero
/// is bounded by what can pass the wait at once (`read.rs`).
#[derive(Debug)]
struct Budget {
    bytes: f64,
    ops: f64,
    at: Instant,
}

impl Budget {
    fn full(cfg: &ReadLimitsConfig, now: Instant) -> Self {
        Self {
            bytes: cfg.project_read_bps as f64,
            ops: cfg.project_read_iops as f64,
            at: now,
        }
    }

    fn refill(&mut self, cfg: &ReadLimitsConfig, now: Instant) {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        let (bps, iops) = (cfg.project_read_bps as f64, cfg.project_read_iops as f64);
        self.bytes = (self.bytes + dt * bps).min(bps);
        self.ops = (self.ops + dt * iops).min(iops);
    }

    fn debit(&mut self, cfg: &ReadLimitsConfig, now: Instant, bytes: u64, ops: u64) {
        self.refill(cfg, now);
        if cfg.project_read_bps > 0 {
            self.bytes -= bytes as f64;
        }
        if cfg.project_read_iops > 0 {
            self.ops -= ops as f64;
        }
    }

    /// How long until the balance is out of debt.
    fn wait(&mut self, cfg: &ReadLimitsConfig, now: Instant) -> Duration {
        self.refill(cfg, now);
        let mut wait: f64 = 0.0;
        if cfg.project_read_bps > 0 {
            wait = wait.max(-self.bytes / cfg.project_read_bps as f64);
        }
        if cfg.project_read_iops > 0 {
            wait = wait.max(-self.ops / cfg.project_read_iops as f64);
        }
        Duration::from_secs_f64(wait.max(0.0))
    }

    #[cfg(test)]
    fn charge(&mut self, cfg: &ReadLimitsConfig, now: Instant, bytes: u64, ops: u64) -> Duration {
        self.debit(cfg, now, bytes, ops);
        self.wait(cfg, now)
    }

    fn is_full(&mut self, cfg: &ReadLimitsConfig, now: Instant) -> bool {
        self.refill(cfg, now);
        self.bytes >= cfg.project_read_bps as f64 && self.ops >= cfg.project_read_iops as f64
    }
}

/// One project's share.
pub(crate) struct ProjectLimits {
    cfg: Arc<ReadLimitsConfig>,
    bodies: Arc<Semaphore>,
    reads: Arc<Semaphore>,
    chunks: Memory,
    /// [`ReadLimits::chunks`].
    all_chunks: Arc<Memory>,
    budget: Mutex<Budget>,
}

/// What an edge response holds for as long as its body lives. It keeps the project's entry
/// too, so the entry (and with it the cap) can't be pruned and replaced by a fresh one while
/// the body is open.
pub(crate) struct BodyPermit {
    _total: OwnedSemaphorePermit,
    _project: OwnedSemaphorePermit,
    _limits: Arc<ProjectLimits>,
}

/// A slot on the pool for one of a project's opens or reads (keeping its entry, as
/// [`BodyPermit`] does).
pub(crate) struct ReadPermit {
    _permit: OwnedSemaphorePermit,
    limits: Arc<ProjectLimits>,
}

impl ReadPermit {
    /// The project the slot is for: the one its read is charged to.
    pub(crate) fn project(&self) -> &Arc<ProjectLimits> {
        &self.limits
    }
}

/// Drop idle entries once the map holds this many.
const PRUNE_AT: usize = 1024;

pub(crate) struct ReadLimits {
    cfg: Arc<ReadLimitsConfig>,
    bodies: Arc<Semaphore>,
    chunks: Arc<Memory>,
    projects: Mutex<HashMap<String, Arc<ProjectLimits>>>,
}

impl ReadLimits {
    pub(crate) fn new(cfg: ReadLimitsConfig) -> Self {
        Self {
            bodies: Arc::new(Semaphore::new(cfg.max_bodies)),
            chunks: Arc::new(Memory::new(cfg.chunk_memory)),
            projects: Mutex::new(HashMap::new()),
            cfg: Arc::new(cfg),
        }
    }

    pub(crate) fn config(&self) -> &ReadLimitsConfig {
        &self.cfg
    }

    pub(crate) fn project(&self, project_id: &str) -> Arc<ProjectLimits> {
        let mut map = self.projects.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(p) = map.get(project_id) {
            return p.clone();
        }
        if map.len() >= PRUNE_AT {
            let now = Instant::now();
            let cfg = &self.cfg;
            // Held by nobody (only the map: no body, read or charge in flight) and refilled:
            // indistinguishable from a fresh entry.
            map.retain(|_, p| {
                Arc::strong_count(p) > 1
                    || !p
                        .budget
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_full(cfg, now)
            });
        }
        let p = Arc::new(ProjectLimits {
            cfg: self.cfg.clone(),
            bodies: Arc::new(Semaphore::new(self.cfg.bodies_per_project)),
            reads: Arc::new(Semaphore::new(self.cfg.reads_per_project)),
            chunks: Memory::new(self.cfg.chunk_memory_per_project),
            all_chunks: self.chunks.clone(),
            budget: Mutex::new(Budget::full(&self.cfg, Instant::now())),
        });
        map.insert(project_id.to_string(), p.clone());
        p
    }

    /// A body permit for `project`, or `None` when the edge or the project is at its limit.
    pub(crate) fn try_body(&self, project: &Arc<ProjectLimits>) -> Option<BodyPermit> {
        let total = self.bodies.clone().try_acquire_owned().ok()?;
        let permit = project.bodies.clone().try_acquire_owned().ok()?;
        Some(BodyPermit {
            _total: total,
            _project: permit,
            _limits: project.clone(),
        })
    }

    #[cfg(test)]
    pub(crate) fn bodies_free(&self) -> usize {
        self.bodies.available_permits()
    }
}

impl ProjectLimits {
    /// A pool slot now, or `None` when the project's queue is full.
    pub(crate) fn try_read(self: &Arc<Self>) -> Option<ReadPermit> {
        let permit = self.reads.clone().try_acquire_owned().ok()?;
        Some(ReadPermit {
            _permit: permit,
            limits: self.clone(),
        })
    }

    /// A pool slot, waiting for one of the project's own to free up.
    pub(crate) async fn read(self: &Arc<Self>) -> ReadPermit {
        let permit = self
            .reads
            .clone()
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        ReadPermit {
            _permit: permit,
            limits: self.clone(),
        }
    }

    /// Room for a chunk of at most `want` bytes.
    pub(crate) fn room(&self, want: usize) -> Room {
        Room::new(want, &self.chunks, &self.all_chunks)
    }

    /// Wait until the project's disk budget is out of debt. Debits nothing, so a caller that
    /// gives up here costs the project nothing.
    pub(crate) async fn out_of_debt(&self) {
        loop {
            let wait = self.budget().wait(&self.cfg, Instant::now());
            if wait.is_zero() {
                return;
            }
            tokio::time::sleep(wait).await;
        }
    }

    /// Whether the project's disk budget is in debt now.
    pub(crate) fn in_debt(&self) -> bool {
        !self.budget().wait(&self.cfg, Instant::now()).is_zero()
    }

    /// Debit what the disk has read. Only [`super::disk::charged`] calls this, with what it
    /// measured.
    pub(crate) fn debit(&self, bytes: u64, ops: u64) {
        self.budget().debit(&self.cfg, Instant::now(), bytes, ops);
    }

    /// Debit a full second of the budget: what a read the kernel couldn't measure is charged
    /// (fail closed; `getrusage` failing is not expected).
    pub(crate) fn debit_unmeasured(&self) {
        let (bytes, ops) = (self.cfg.project_read_bps, self.cfg.project_read_iops);
        self.debit(bytes, ops);
    }

    fn budget(&self) -> std::sync::MutexGuard<'_, Budget> {
        self.budget.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How long a reader would wait now (tests).
    #[cfg(test)]
    pub(crate) fn debt_wait(&self) -> Duration {
        self.budget().wait(&self.cfg, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> ReadLimitsConfig {
        ReadLimitsConfig {
            threads: 1,
            max_bodies: 3,
            bodies_per_project: 2,
            reads_per_project: 1,
            project_read_bps: 1000,
            project_read_iops: 10,
            ..ReadLimitsConfig::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_budget_holds_a_project_to_its_rate() {
        let cfg = cfg();
        let mut b = Budget::full(&cfg, Instant::now());
        // One second's worth is free; the next costs its time.
        assert_eq!(b.charge(&cfg, Instant::now(), 1000, 1), Duration::ZERO);
        assert_eq!(
            b.charge(&cfg, Instant::now(), 500, 1),
            Duration::from_millis(500)
        );
        tokio::time::advance(Duration::from_millis(500)).await;
        // Paid off, nothing banked: the next byte waits.
        assert!(b.charge(&cfg, Instant::now(), 1, 0) > Duration::ZERO);
        // Operations bind too: eleven tiny misses in one instant.
        let mut b = Budget::full(&cfg, Instant::now());
        for _ in 0..10 {
            assert_eq!(b.charge(&cfg, Instant::now(), 1, 1), Duration::ZERO);
        }
        assert_eq!(
            b.charge(&cfg, Instant::now(), 1, 1),
            Duration::from_millis(100)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn idle_time_refills_no_more_than_a_second() {
        let cfg = cfg();
        let mut b = Budget::full(&cfg, Instant::now());
        tokio::time::advance(Duration::from_secs(3600)).await;
        assert!(b.is_full(&cfg, Instant::now()));
        assert_eq!(b.charge(&cfg, Instant::now(), 1000, 0), Duration::ZERO);
        assert!(b.charge(&cfg, Instant::now(), 1, 0) > Duration::ZERO);
    }

    #[test]
    fn zero_means_unlimited() {
        let cfg = ReadLimitsConfig {
            project_read_bps: 0,
            project_read_iops: 0,
            ..cfg()
        };
        let mut b = Budget::full(&cfg, Instant::now());
        assert_eq!(
            b.charge(&cfg, Instant::now(), u64::MAX / 2, 1 << 40),
            Duration::ZERO
        );
    }

    #[test]
    fn body_permits_bound_each_project_and_the_total() {
        let limits = ReadLimits::new(cfg());
        let (a, b) = (limits.project("a"), limits.project("b"));
        let a1 = limits.try_body(&a).unwrap();
        let _a2 = limits.try_body(&a).unwrap();
        assert!(limits.try_body(&a).is_none(), "a is at its own cap");
        let _b1 = limits.try_body(&b).unwrap();
        // b is under its cap, but the edge is full.
        assert!(limits.try_body(&b).is_none());
        // A refusal by the project's cap must not leak the server-wide permit it took first.
        assert_eq!(limits.bodies_free(), 0);
        drop(a1);
        assert_eq!(limits.bodies_free(), 1);
        assert!(limits.try_body(&a).is_some());
        assert_eq!(
            limits.bodies_free(),
            1,
            "the permit came back with the body"
        );
    }

    #[test]
    fn idle_entries_are_pruned_and_busy_ones_kept() {
        let limits = ReadLimits::new(cfg());
        let busy = limits.project("busy");
        let _held = limits.try_body(&busy).unwrap();
        drop(busy);
        for i in 0..PRUNE_AT + 10 {
            limits.project(&format!("p{i}"));
        }
        let map = limits.projects.lock().unwrap();
        assert!(
            map.contains_key("busy"),
            "a body is open: its permits must survive"
        );
        assert!(map.len() < PRUNE_AT + 10, "idle entries are dropped");
    }
}

//! Per-project write gate: the seam between project delete and the request paths that write
//! per-id state outside the control store (git receive-pack → `git/{id}.git`, the object-store
//! service → `objectstore/{id}`).
//!
//! Those paths authenticate, then do slow work (stream a body, run `git receive-pack`) before
//! they write. Without a gate, a request that passed its project check just before a delete
//! could write AFTER the cleanup removed the tree — and once the id is re-registered, into the
//! NEXT tenant's repo or bucket root (or lazily recreate the root the next owner then inherits).
//!
//! The protocol (P0-DEL-1):
//! - A writer [`enter`](ProjectWriteGates::enter)s the gate (shared) and, while holding it,
//!   checks that the project still exists and is owned by the tenant it authenticated as — at
//!   the latest right before its first write. It holds the gate until it has written.
//! - Delete tombstones the project row first, then [`drain`](ProjectWriteGates::drain)s
//!   (exclusive) before it removes any of those trees. Draining signals every holder
//!   ([`ProjectWriteGuard::draining`]) so one still streaming a body aborts at once (as on a
//!   client disconnect); one already writing finishes. The drain is bounded: on timeout the
//!   cleanup step FAILS, so the tombstone stays and the retry drains again.
//!
//! Why ownership alone is enough (no per-registration generation): the tombstone is cleared
//! only by a cleanup pass that held the drain, and a writer holds the gate across its check
//! and its write. So while a writer is inside, the id can't have been re-registered since its
//! check — by anyone, the old owner included. "Exists and owned by `owner`" under the gate
//! therefore names the same registration the writer authenticated against.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tokio::sync::{Notify, OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// Gate entries are held weakly (a gate nobody holds coordinates nothing); dead ones are
/// pruned once the map grows past this, so it stays bounded by the projects in use.
const PRUNE_AT: usize = 1024;

struct Gate {
    rw: Arc<RwLock<()>>,
    /// Drains in progress (waiting for, or holding, the exclusive side).
    draining: AtomicUsize,
    notify: Notify,
}

/// The per-project write gates, shared by the control plane (delete) and the object-store
/// service. One instance per server process: every party must hold the SAME `Arc`.
#[derive(Default)]
pub struct ProjectWriteGates {
    gates: Mutex<HashMap<String, Weak<Gate>>>,
}

/// A writer's shared hold on a project's gate. See the module docs for what the holder must
/// check while holding it.
pub struct ProjectWriteGuard {
    gate: Arc<Gate>,
    _read: OwnedRwLockReadGuard<()>,
}

/// Delete's exclusive hold: no writer is inside, and none can enter, until it drops.
pub struct ProjectDrainGuard {
    _write: OwnedRwLockWriteGuard<()>,
    _mark: DrainMark,
}

/// Counts a drain in progress on its gate for as long as it lives (waiting or holding).
struct DrainMark(Arc<Gate>);

impl Drop for DrainMark {
    fn drop(&mut self) {
        self.0.draining.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The drain timed out: a writer is still inside.
#[derive(Debug)]
pub struct DrainTimeout(pub Duration);

impl std::fmt::Display for DrainTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "in-flight writes (git push / object-store upload) did not drain within {:?}",
            self.0
        )
    }
}

impl std::error::Error for DrainTimeout {}

impl ProjectWriteGates {
    fn gate(&self, id: &str) -> Arc<Gate> {
        let mut map = self.gates.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(g) = map.get(id).and_then(Weak::upgrade) {
            return g;
        }
        if map.len() >= PRUNE_AT {
            map.retain(|_, w| w.strong_count() > 0);
        }
        let g = Arc::new(Gate {
            rw: Arc::new(RwLock::new(())),
            draining: AtomicUsize::new(0),
            notify: Notify::new(),
        });
        map.insert(id.to_string(), Arc::downgrade(&g));
        g
    }

    /// Enter `id`'s gate as a writer (shared). Waits while a delete holds it — and, the lock
    /// being write-preferring, while one is queued for it. Never enter twice in one request:
    /// a queued drain between the two would deadlock it.
    pub async fn enter(&self, id: &str) -> ProjectWriteGuard {
        let gate = self.gate(id);
        let read = gate.rw.clone().read_owned().await;
        ProjectWriteGuard { gate, _read: read }
    }

    /// [`enter`](Self::enter) without waiting: `None` while a delete holds the gate or is
    /// queued for it. For a holder of ANOTHER project's gate that must read this one (the slow
    /// tier's per-tenant budget): waiting there could deadlock two deletes against two such
    /// readers, and a project being deleted is no one to wait for.
    pub fn try_enter(&self, id: &str) -> Option<ProjectWriteGuard> {
        let gate = self.gate(id);
        let read = gate.rw.clone().try_read_owned().ok()?;
        Some(ProjectWriteGuard { gate, _read: read })
    }

    /// Drain `id`'s writers and lock new ones out, for at most `within`. Holders are told to
    /// abort ([`ProjectWriteGuard::draining`]); the guard returned means none is inside.
    pub async fn drain(
        &self,
        id: &str,
        within: Duration,
    ) -> Result<ProjectDrainGuard, DrainTimeout> {
        let gate = self.gate(id);
        gate.draining.fetch_add(1, Ordering::SeqCst);
        let mark = DrainMark(gate.clone());
        gate.notify.notify_waiters();
        match tokio::time::timeout(within, gate.rw.clone().write_owned()).await {
            Ok(write) => Ok(ProjectDrainGuard {
                _write: write,
                _mark: mark,
            }),
            Err(_) => Err(DrainTimeout(within)), // `mark` drops: no longer draining
        }
    }
}

impl ProjectWriteGuard {
    /// Resolves once a delete starts draining this project. A holder that is still reading
    /// its request should then abort (exactly as on a client disconnect) and release.
    pub async fn draining(&self) {
        loop {
            let notified = self.gate.notify.notified();
            tokio::pin!(notified);
            // Register before checking, so a drain starting in between can't be missed.
            notified.as_mut().enable();
            if self.gate.draining.load(Ordering::SeqCst) > 0 {
                return;
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn try_enter_refuses_while_a_drain_holds_or_waits() {
        let gates = Arc::new(ProjectWriteGates::default());
        let held = gates.try_enter("p").expect("an idle gate admits");
        // A drain queued behind the holder already locks new writers out.
        let g2 = gates.clone();
        let drain = tokio::spawn(async move { g2.drain("p", Duration::from_secs(5)).await });
        tokio::time::timeout(Duration::from_secs(5), held.draining())
            .await
            .unwrap();
        assert!(gates.try_enter("p").is_none());
        assert!(
            gates.try_enter("q").is_some(),
            "other projects are unaffected"
        );
        drop(held);
        let guard = drain.await.unwrap().unwrap();
        assert!(gates.try_enter("p").is_none());
        drop(guard);
        assert!(gates.try_enter("p").is_some());
    }

    #[tokio::test]
    async fn drain_waits_for_writers_and_signals_them() {
        let gates = Arc::new(ProjectWriteGates::default());
        let w = gates.enter("p").await;
        // Another project's writer is never affected.
        let other = gates.enter("q").await;
        let g2 = gates.clone();
        let drain = tokio::spawn(async move { g2.drain("p", Duration::from_secs(5)).await });
        // The holder is told to abort…
        tokio::time::timeout(Duration::from_secs(5), w.draining())
            .await
            .expect("writer was not signalled");
        assert!(
            !drain.is_finished(),
            "drain returned while a writer was inside"
        );
        drop(w);
        // …and the drain completes once it leaves.
        let d = drain.await.unwrap().expect("drained");
        // While drained, a new writer waits.
        let g3 = gates.clone();
        let late = tokio::spawn(async move { g3.enter("p").await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!late.is_finished(), "a writer entered a drained gate");
        drop(d);
        let late = late.await.unwrap();
        // After the drain, `draining` no longer fires for new holders.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), late.draining())
                .await
                .is_err()
        );
        drop(other);
    }

    #[tokio::test]
    async fn drain_times_out_while_a_writer_stays() {
        let gates = ProjectWriteGates::default();
        let _w = gates.enter("p").await;
        let r = gates.drain("p", Duration::from_millis(50)).await;
        assert!(r.is_err());
    }
}

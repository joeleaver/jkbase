//! Counting what the edge serves (design, "Metering, quota and waking"): bytes the proxy sends
//! for a project are counted HERE, against that project, once. They never cross the VM's
//! network device, so the TAP counters the metering loop reads don't see them; the loop drains
//! this meter each tick into the same hourly buckets and monthly bandwidth total.
//!
//! Only answers the edge actually sends are counted. In compare mode the VM answers, the TAP
//! counts it as it always has, and nothing is added here.

use super::resolve::Declined;
use jkbase_routing::VmReason;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// Per-project byte counts since the last drain: `(rx, tx)` — request bytes in, response bytes
/// out (head and body, as sent).
#[derive(Clone, Default)]
pub struct EdgeMeter {
    counts: Arc<Mutex<HashMap<String, (u64, u64)>>>,
}

impl EdgeMeter {
    pub(crate) fn add(&self, project_id: &str, rx: u64, tx: u64) {
        if rx == 0 && tx == 0 {
            return;
        }
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = counts.entry(project_id.to_string()).or_default();
        entry.0 = entry.0.saturating_add(rx);
        entry.1 = entry.1.saturating_add(tx);
    }

    /// Take every count since the last drain. Each byte is returned by exactly one drain.
    pub fn drain(&self) -> HashMap<String, (u64, u64)> {
        std::mem::take(&mut *self.counts.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// What became of the requests the edge looked at, since start (or the last
/// [`EdgeStats::drain`]).
#[derive(Default)]
pub struct EdgeStats {
    /// Requests sampled for comparison.
    pub(crate) sampled: AtomicU64,
    /// The edge's answer matched the VM's.
    pub(crate) matched: AtomicU64,
    /// It didn't (logged, with the fields that differ).
    pub(crate) mismatched: AtomicU64,
    /// Requests the edge left to the VM, by why. Counted in both modes: for a sampled request
    /// in compare mode (nothing to compare), for every one in serve mode.
    pub(crate) declined: DeclineCounters,
    /// The VM's answer couldn't be observed whole (client gone, too slow, tap overflow).
    pub(crate) incomplete: AtomicU64,
    /// Not sampled because the comparison budget was in use.
    pub(crate) busy: AtomicU64,
    /// Answers the edge served itself (serve mode).
    pub(crate) served: AtomicU64,
    /// Serve-mode requests left to the VM because the edge or the project was at a read limit.
    pub(crate) limited: AtomicU64,
    /// Connections closed: the visitor took an edge answer too slowly.
    pub(crate) too_slow: AtomicU64,
}

/// [`Declined`], counted. The app's own requests (`server`, `function`) are the VM's by design.
/// `no_tree` and `tables` come before the routing decision, so they may be either kind; `unsure`
/// is a static request the edge couldn't answer.
#[derive(Default)]
pub(crate) struct DeclineCounters {
    server: AtomicU64,
    function: AtomicU64,
    no_tree: AtomicU64,
    tables: AtomicU64,
    unsure: AtomicU64,
    other: AtomicU64,
}

impl DeclineCounters {
    pub(crate) fn bump(&self, why: Declined) {
        EdgeStats::bump(match why {
            Declined::Routing(VmReason::Server) => &self.server,
            Declined::Routing(VmReason::Function) => &self.function,
            Declined::NoTree => &self.no_tree,
            Declined::Tables => &self.tables,
            Declined::Unsure => &self.unsure,
            Declined::Routing(VmReason::Platform | VmReason::Upgrade | VmReason::Method) => {
                &self.other
            }
        });
    }
}

/// A point-in-time copy of the decline counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeclinedSnapshot {
    /// A server route: the project's app.
    pub server: u64,
    /// A function route.
    pub function: u64,
    /// No tree on the host for the served version.
    pub no_tree: u64,
    /// The routing tables were refused or unreadable.
    pub tables: u64,
    /// A symlink, a mount or an unusual entry.
    pub unsure: u64,
    /// A platform path, an upgrade or a method: normally never gets this far.
    pub other: u64,
}

impl DeclinedSnapshot {
    pub fn total(&self) -> u64 {
        self.server + self.function + self.no_tree + self.tables + self.unsure + self.other
    }
}

/// A point-in-time copy of [`EdgeStats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EdgeStatsSnapshot {
    pub sampled: u64,
    pub matched: u64,
    pub mismatched: u64,
    pub declined: DeclinedSnapshot,
    pub incomplete: u64,
    pub busy: u64,
    pub served: u64,
    pub limited: u64,
    /// Connections closed because the visitor took an edge answer too slowly.
    pub too_slow: u64,
}

impl EdgeStatsSnapshot {
    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }
}

impl EdgeStats {
    pub(crate) fn bump(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn read(&self, f: impl Fn(&AtomicU64) -> u64) -> EdgeStatsSnapshot {
        EdgeStatsSnapshot {
            sampled: f(&self.sampled),
            matched: f(&self.matched),
            mismatched: f(&self.mismatched),
            declined: DeclinedSnapshot {
                server: f(&self.declined.server),
                function: f(&self.declined.function),
                no_tree: f(&self.declined.no_tree),
                tables: f(&self.declined.tables),
                unsure: f(&self.declined.unsure),
                other: f(&self.declined.other),
            },
            incomplete: f(&self.incomplete),
            busy: f(&self.busy),
            served: f(&self.served),
            limited: f(&self.limited),
            too_slow: f(&self.too_slow),
        }
    }

    pub fn snapshot(&self) -> EdgeStatsSnapshot {
        self.read(|c| c.load(Ordering::Relaxed))
    }

    /// Read and reset (the metering loop's per-tick log line).
    pub fn drain(&self) -> EdgeStatsSnapshot {
        self.read(|c| c.swap(0, Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_byte_is_drained_once() {
        let m = EdgeMeter::default();
        m.add("a", 10, 100);
        m.add("a", 1, 2);
        m.add("b", 0, 0);
        let first = m.drain();
        assert_eq!(first.get("a"), Some(&(11, 102)));
        assert!(!first.contains_key("b"), "nothing served, nothing recorded");
        assert!(m.drain().is_empty());
    }
}

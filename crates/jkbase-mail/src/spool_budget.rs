//! Spooled bytes, counted once for the whole edge (design §4(b), "Global spool cap").
//!
//! The spool shares a disk with tenant VM data, so beside each project's `mail_queued_bytes`
//! ceiling (inbound and outbound together, §4(i)) there is a host-wide ceiling on what the edge
//! keeps on disk. Both spools — outbound ([`crate::spool`]) and inbound ([`crate::inbound::spool`])
//! — reserve here before they write, so at the ceiling new mail is refused (`452` on SMTP, `503` on
//! the API), never a full host disk.
//!
//! A reservation charges `host` bytes to the host total and `size` bytes to each named project.
//! They differ for inbound mail: one body on disk is shared by every recipient's copy, so it costs
//! the host once but costs each recipient project its full size (each project's quota is about
//! what it holds, not about how the edge stores it).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Why a reservation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Over {
    /// The host-wide ceiling: everyone waits.
    Host,
    /// This project's own ceiling.
    Project(String),
}

#[derive(Default)]
struct State {
    total: u64,
    projects: HashMap<String, u64>,
}

pub struct SpoolBudget {
    host_max: u64,
    st: Mutex<State>,
}

impl SpoolBudget {
    pub fn new(host_max: u64) -> Arc<SpoolBudget> {
        Arc::new(SpoolBudget {
            host_max,
            st: Mutex::new(State::default()),
        })
    }

    /// No host ceiling (tests, and callers that only want the per-project ledger).
    pub fn unlimited() -> Arc<SpoolBudget> {
        Self::new(u64::MAX)
    }

    pub fn host_max(&self) -> u64 {
        self.host_max
    }

    /// Bytes held now, host-wide.
    pub fn total(&self) -> u64 {
        self.st.lock().unwrap().total
    }

    /// Bytes held now for `project`.
    pub fn project(&self, project: &str) -> u64 {
        self.st
            .lock()
            .unwrap()
            .projects
            .get(project)
            .copied()
            .unwrap_or(0)
    }

    /// At (or past) the host ceiling: nothing new fits.
    pub fn host_full(&self) -> bool {
        self.total() >= self.host_max
    }

    /// Reserve `host` bytes host-wide and `size` for each `(project, its ceiling)`, all or nothing.
    pub fn reserve(&self, host: u64, size: u64, projects: &[(&str, u64)]) -> Result<(), Over> {
        let mut st = self.st.lock().unwrap();
        if st.total.saturating_add(host) > self.host_max {
            return Err(Over::Host);
        }
        for (p, max) in projects {
            let cur = st.projects.get(*p).copied().unwrap_or(0);
            if cur.saturating_add(size) > *max {
                return Err(Over::Project((*p).to_string()));
            }
        }
        st.total += host;
        for (p, _) in projects {
            *st.projects.entry((*p).to_string()).or_insert(0) += size;
        }
        Ok(())
    }

    /// Count what is already on disk (rebuilding the ledger at open): no ceiling applies.
    pub fn restore(&self, host: u64, size: u64, projects: &[&str]) {
        let mut st = self.st.lock().unwrap();
        st.total = st.total.saturating_add(host);
        for p in projects {
            *st.projects.entry((*p).to_string()).or_insert(0) += size;
        }
    }

    /// Give back `host` bytes host-wide and `size` for each of `projects`.
    pub fn release(&self, host: u64, size: u64, projects: &[&str]) {
        let mut st = self.st.lock().unwrap();
        st.total = st.total.saturating_sub(host);
        for p in projects {
            if let Some(cur) = st.projects.get_mut(*p) {
                *cur = cur.saturating_sub(size);
                if *cur == 0 {
                    st.projects.remove(*p);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_project_ceilings_are_all_or_nothing() {
        let b = SpoolBudget::new(100);
        assert_eq!(b.reserve(60, 60, &[("a", 80)]), Ok(()));
        // Over a's ceiling: nothing is charged, not even the host part.
        assert_eq!(
            b.reserve(30, 30, &[("b", 80), ("a", 80)]),
            Err(Over::Project("a".into()))
        );
        assert_eq!((b.total(), b.project("b")), (60, 0));
        // Over the host ceiling.
        assert_eq!(b.reserve(41, 41, &[("b", 80)]), Err(Over::Host));
        // One shared body, two projects: the host pays once.
        assert_eq!(b.reserve(40, 40, &[("b", 80), ("c", 80)]), Ok(()));
        assert_eq!((b.total(), b.project("b"), b.project("c")), (100, 40, 40));
        assert!(b.host_full());
        b.release(40, 40, &["b", "c"]);
        b.release(60, 60, &["a"]);
        assert_eq!((b.total(), b.project("a"), b.project("b")), (0, 0, 0));
        assert!(!b.host_full());
    }

    #[test]
    fn restore_ignores_ceilings() {
        let b = SpoolBudget::new(10);
        b.restore(50, 50, &["a"]);
        assert!(b.host_full());
        assert_eq!(b.project("a"), 50);
        assert_eq!(b.reserve(1, 1, &[("z", 100)]), Err(Over::Host));
    }
}

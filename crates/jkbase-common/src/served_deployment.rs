//! Which deployment each project SERVES (static-edge design, Part A "Which version"): the shared
//! in-memory table the proxy will read, written by the control plane at each activation's commit
//! point. Not `live`: a deploy repoints `live` before the old VM stops, and a refused deploy
//! points it back, so a reader following `live` would serve pages from a deploy that never
//! happened.
//!
//! No entry means "no static answer": the request takes the VM path, which is always correct.
//! So every writer fails toward removing an entry, never toward keeping a stale one.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

/// One activation (deploy or rollback) a project serves, as persisted by the control store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServedDeployment {
    /// 128 random bits (hex) minted per activation and never reused: not per project, not per
    /// version. Version numbers restart when a deleted project's slug is claimed again, so a key
    /// built from them would hand the old owner's cached files to the new one; cache keys carry
    /// this instead. Random rather than a counter, so a store restored from a backup can't hand
    /// out an id again either.
    pub deployment_id: String,
    pub version: u64,
    /// Unix seconds at the commit point. The served `Last-Modified`: a file's own mtime is
    /// tenant-chosen and, after a rollback, older than what visitors already hold.
    pub activated_at: u64,
}

/// project id → the deployment it serves. Cheap to clone (one shared map). Readers take a short
/// read lock and never wait on I/O: writers do their store I/O under a separate writer lock and
/// hold the map's write lock only to apply the result.
#[derive(Clone, Default)]
pub struct ServedDeployments {
    map: Arc<RwLock<HashMap<String, ServedDeployment>>>,
    /// Serializes writers across their store I/O, so two writes can't land out of order.
    writer: Arc<Mutex<()>>,
    /// Per project with files being sent: set when it is deleted ([`Lifetime`]).
    lifetimes: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
}

/// Whether the project an answer comes from still exists. The table's entry can't tell: it is also
/// gone for a moment during each deploy, which a download of the old version may outlive.
#[derive(Clone)]
pub struct Lifetime(Arc<AtomicBool>);

impl Lifetime {
    pub fn is_over(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Drop the lifetimes nobody holds once there are this many.
const PRUNE_LIFETIMES_AT: usize = 1024;

impl ServedDeployments {
    /// The deployment `project_id` serves, or `None`: take the VM path.
    pub fn get(&self, project_id: &str) -> Option<ServedDeployment> {
        self.map
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(project_id)
            .cloned()
    }

    /// Every project's, as of now.
    pub fn all(&self) -> Vec<(String, ServedDeployment)> {
        (self.map.read())
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(id, d)| (id.clone(), d.clone()))
            .collect()
    }

    /// The lifetime of the project now called `project_id`. Take it before [`Self::get`]: with an
    /// entry still there after it, it is that entry's project's.
    pub fn lifetime(&self, project_id: &str) -> Lifetime {
        let mut all = (self.lifetimes.lock()).unwrap_or_else(PoisonError::into_inner);
        if all.len() >= PRUNE_LIFETIMES_AT {
            all.retain(|_, over| Arc::strong_count(over) > 1);
        }
        Lifetime(all.entry(project_id.to_string()).or_default().clone())
    }

    /// `project_id` was deleted, and its entry dropped: end what is still being sent from it. The
    /// next project of that name gets a lifetime of its own.
    pub fn end(&self, project_id: &str) {
        let mut all = (self.lifetimes.lock()).unwrap_or_else(PoisonError::into_inner);
        if let Some(over) = all.remove(project_id) {
            over.store(true, Ordering::Relaxed);
        }
    }

    /// Set (`Some`) or drop (`None`) `project_id`'s entry to what `read` returns. `read` runs
    /// under the writer lock, so of two syncs of one project the later one reads the newer
    /// stored entry and its result is the one applied. A failed `read` drops the entry (no
    /// static answer beats a stale one) and is returned.
    pub fn sync<E>(
        &self,
        project_id: &str,
        read: impl FnOnce() -> Result<Option<ServedDeployment>, E>,
    ) -> Result<(), E> {
        let _writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let read = read();
        let mut map = self.map.write().unwrap_or_else(PoisonError::into_inner);
        match read {
            Ok(Some(entry)) => {
                map.insert(project_id.to_string(), entry);
                Ok(())
            }
            Ok(None) => {
                map.remove(project_id);
                Ok(())
            }
            Err(e) => {
                map.remove(project_id);
                Err(e)
            }
        }
    }

    /// Replace the whole table with `read`'s entries (boot). A failed `read` leaves the table
    /// EMPTY (everything takes the VM path) and is returned.
    pub fn rebuild<E>(
        &self,
        read: impl FnOnce() -> Result<Vec<(String, ServedDeployment)>, E>,
    ) -> Result<usize, E> {
        let _writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let read = read();
        let mut map = self.map.write().unwrap_or_else(PoisonError::into_inner);
        map.clear();
        map.extend(read?);
        Ok(map.len())
    }

    pub fn len(&self) -> usize {
        self.map
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, version: u64) -> ServedDeployment {
        ServedDeployment {
            deployment_id: id.to_string(),
            version,
            activated_at: 7,
        }
    }

    #[test]
    fn sync_sets_drops_and_fails_toward_no_entry() {
        let t = ServedDeployments::default();
        t.sync::<()>("app", || Ok(Some(entry("a", 1)))).unwrap();
        assert_eq!(t.get("app"), Some(entry("a", 1)));
        t.sync::<()>("app", || Ok(None)).unwrap();
        assert_eq!(t.get("app"), None);
        t.sync::<()>("app", || Ok(Some(entry("b", 2)))).unwrap();
        assert_eq!(t.sync("app", || Err("store down")), Err("store down"));
        assert_eq!(
            t.get("app"),
            None,
            "a failed read must not keep a stale entry"
        );
    }

    #[test]
    fn rebuild_replaces_everything_and_a_failure_leaves_it_empty() {
        let t = ServedDeployments::default();
        t.sync::<()>("gone", || Ok(Some(entry("g", 1)))).unwrap();
        let n = t
            .rebuild::<()>(|| Ok(vec![("app".to_string(), entry("a", 3))]))
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(t.get("gone"), None);
        assert_eq!(t.get("app"), Some(entry("a", 3)));
        assert_eq!(t.rebuild(|| Err("store down")), Err("store down"));
        assert!(t.is_empty());
    }
}

//! The files being sent to the CDN at this moment, so that a change stops the old ones: an answer
//! read before a file changed and finished after its purge would be cached for good. In memory
//! alone, as a fetch doesn't outlive the process; one whose last bytes were already handed on is
//! what the second purge is for ([`CdnPurges`]).

use super::cdn_mark::lock;
use super::*;
use jkbase_common::config::AccessClass;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Fetches {
    running: Mutex<Running>,
    /// Woken when a purge is on record.
    pub(super) purges: Notify,
}

#[derive(Default)]
struct Running {
    next: u64,
    of: HashMap<String, HashMap<u64, Arc<Fetch>>>,
}

struct Fetch {
    path: String,
    stale: AtomicBool,
}

impl Fetches {
    /// After the change is in the store: a fetch that begins later reads the new state.
    pub(super) fn outdate(&self, project_id: &str, what: &CdnPurge) {
        for f in lock(&self.running).of.get(project_id).into_iter().flatten() {
            let this = match what {
                CdnPurge::Everything => true,
                CdnPurge::File(path) => f.1.path == *path,
            };
            if this {
                f.1.stale.store(true, Ordering::Release);
            }
        }
    }
}

/// One fetch by the CDN, from before its file is looked up until its last byte.
pub struct CdnFetch {
    all: Arc<Fetches>,
    project_id: String,
    id: u64,
    this: Arc<Fetch>,
}

impl CdnFetch {
    /// What it reads may be out of date, so it must not end as a whole answer.
    pub fn is_stale(&self) -> bool {
        self.this.stale.load(Ordering::Acquire)
    }
}

impl Drop for CdnFetch {
    fn drop(&mut self) {
        let mut running = lock(&self.all.running);
        if let Some(of) = running.of.get_mut(&self.project_id) {
            of.remove(&self.id);
            if of.is_empty() {
                running.of.remove(&self.project_id);
            }
        }
    }
}

impl Store {
    /// The CDN begins to fetch `path` ([`jkbase_common::cdn::file_path`]). Before looking it up.
    pub fn cdn_fetch(&self, project_id: &str, path: String) -> CdnFetch {
        let this = Arc::new(Fetch {
            path,
            stale: AtomicBool::new(false),
        });
        let mut running = lock(&self.cdn_fetches.running);
        running.next += 1;
        let id = running.next;
        (running.of.entry(project_id.into()).or_default()).insert(id, this.clone());
        drop(running);
        CdnFetch {
            all: self.cdn_fetches.clone(),
            project_id: project_id.into(),
            id,
            this,
        }
    }

    /// An object is about to be written or deleted. If this fails it must not be.
    pub fn cdn_file_changing(&self, project_id: &str, bucket: &str, key: &str) -> Result<()> {
        match self.cdn_cached_path(project_id, bucket, key)? {
            Some(path) => self.cdn_add_second_purge(project_id, CdnPurge::File(path)),
            None => Ok(()),
        }
    }

    /// An object was written or deleted. Once the change is in the object store, before it is
    /// reported done.
    pub fn cdn_file_changed(&self, project_id: &str, bucket: &str, key: &str) -> Result<()> {
        match self.cdn_cached_path(project_id, bucket, key)? {
            Some(path) => self
                .cdn_add_purge(project_id, CdnPurge::File(path))
                .map(drop),
            None => Ok(()),
        }
    }

    /// The path a file is cached under, if it can be.
    fn cdn_cached_path(&self, project_id: &str, bucket: &str, key: &str) -> Result<Option<String>> {
        if !self.cdn_has_zone(project_id)? {
            return Ok(None);
        }
        // What isn't public now is not in the cache: closing it purged everything
        // ([`Store::stage_access`]). A map that can't be read doesn't say.
        let map = self.project_access_map(project_id);
        if map.is_ok_and(|m| m.class(bucket, key) != AccessClass::Public) {
            return Ok(None);
        }
        Ok(Some(jkbase_common::cdn::file_path(bucket, key)))
    }

    /// Woken when there is something to purge.
    pub fn cdn_purges_asked(&self) -> &Notify {
        &self.cdn_fetches.purges
    }
}

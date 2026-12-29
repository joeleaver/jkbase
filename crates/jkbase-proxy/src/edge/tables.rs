//! The routing tables of the deployments the edge serves, parsed once each. Reading them takes
//! two files of up to [`MAX_TABLE_BYTES`] and a lookup per site they name, which a request may
//! not cost each time: a tenant chooses both, and its visitors choose how often.
//!
//! Keyed by deployment id. An id is minted per activation and never reused, and the tree it
//! names is complete before the version table names the id and never written after, so an entry
//! can't go stale; there is nothing to invalidate.
//!
//! Bounded by [`MAX_WEIGHT`] in all, the longest unused going first. A tenant with many large
//! tables can push others out; that costs those a re-read, charged and bounded as any other.
//!
//! [`MAX_TABLE_BYTES`]: jkbase_routing::tables::MAX_TABLE_BYTES

use jkbase_routing::Tables;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Most the entries may weigh together: [`PARSED`] times the bytes of the files they came from
/// (nothing for a refusal, which keeps nothing), plus [`ENTRY_WEIGHT`] each.
const MAX_WEIGHT: usize = 64 * 1024 * 1024;
/// What an entry weighs beside its files, so that small ones are bounded in number too.
const ENTRY_WEIGHT: usize = 16 * 1024;
/// What a table takes parsed for each byte of its file, about: many tiny sites are the worst.
/// (Tiny headers take more, but there are few of them: `MAX_TABLE_HEADERS`.)
const PARSED: usize = 4;
/// How long a refusal holds. The tables themselves won't change, but a read may have failed for
/// a passing reason.
const REFUSED_FOR: Duration = Duration::from_secs(60);

/// A deployment's tables, or `None` when the edge refuses them: the VM answers.
pub(crate) type Known = Option<Arc<Tables>>;

struct Entry {
    tables: Known,
    weight: usize,
    at: Instant,
    /// [`Inner::clock`] at its last use.
    used: u64,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    /// The entries' ids by [`Entry::used`], the longest unused first.
    order: BTreeMap<u64, String>,
    weight: usize,
    clock: u64,
}

impl Inner {
    fn remove(&mut self, id: &str) {
        if let Some(e) = self.entries.remove(id) {
            self.weight -= e.weight;
            self.order.remove(&e.used);
        }
    }
}

#[derive(Default)]
pub(crate) struct TableCache(Mutex<Inner>);

impl TableCache {
    /// What is known of deployment `id`, or `None` when its tables have to be read.
    pub(crate) fn get(&self, id: &str) -> Option<Known> {
        let mut inner = self.lock();
        let inner = &mut *inner;
        let entry = inner.entries.get_mut(id)?;
        if entry.tables.is_none() && entry.at.elapsed() >= REFUSED_FOR {
            return None;
        }
        inner.clock += 1;
        if let Some(id) = inner.order.remove(&entry.used) {
            inner.order.insert(inner.clock, id);
        }
        entry.used = inner.clock;
        Some(entry.tables.clone())
    }

    /// Keep what reading deployment `id`'s tables gave, from `bytes` bytes of files.
    pub(crate) fn put(&self, id: &str, tables: Known, bytes: usize) {
        let parsed = if tables.is_some() { PARSED * bytes } else { 0 };
        let weight = ENTRY_WEIGHT + parsed;
        let mut inner = self.lock();
        inner.remove(id);
        while inner.weight + weight > MAX_WEIGHT {
            let Some(oldest) = inner.order.first_key_value().map(|(_, id)| id.clone()) else {
                break;
            };
            inner.remove(&oldest);
        }
        inner.clock += 1;
        let used = inner.clock;
        inner.weight += weight;
        inner.order.insert(used, id.to_string());
        inner.entries.insert(
            id.to_string(),
            Entry {
                tables,
                weight,
                at: Instant::now(),
                used,
            },
        );
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables() -> Known {
        Some(Arc::new(Tables::default()))
    }

    #[test]
    fn the_longest_unused_go_when_it_is_full() {
        let cache = TableCache::default();
        let bytes = (MAX_WEIGHT / 4 - ENTRY_WEIGHT) / PARSED;
        for id in ["a", "b", "c", "d"] {
            cache.put(id, tables(), bytes);
        }
        assert!(cache.get("a").is_some());
        cache.put("e", tables(), bytes);
        assert!(cache.get("b").is_none(), "unused the longest");
        assert!(cache.get("a").is_some() && cache.get("e").is_some());
        // Put again, an entry weighs once.
        cache.put("e", tables(), bytes);
        assert_eq!(cache.lock().weight, MAX_WEIGHT);
        // Small ones are bounded too.
        for i in 0..2 * MAX_WEIGHT / ENTRY_WEIGHT {
            cache.put(&format!("s{i}"), None, 0);
        }
        let inner = cache.lock();
        assert_eq!(inner.entries.len(), MAX_WEIGHT / ENTRY_WEIGHT);
        assert_eq!(inner.weight, MAX_WEIGHT);
        assert_eq!(inner.order.len(), inner.entries.len());
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_tried_again_and_tables_are_kept() {
        let cache = TableCache::default();
        cache.put("bad", None, 0);
        cache.put("good", tables(), 0);
        assert!(matches!(cache.get("bad"), Some(None)));
        tokio::time::advance(REFUSED_FOR).await;
        assert!(cache.get("bad").is_none(), "to be read again");
        assert!(matches!(cache.get("good"), Some(Some(_))));
    }
}

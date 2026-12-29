//! What is still to be purged from the CDN. A purge that is lost leaves a deleted or no longer
//! public file at the edge, so each is on record before the change it follows is reported done,
//! and stays until the provider has taken it.
//!
//! The provider limits purges for the whole account. A tenant rewriting files in a loop is kept
//! from using that up by folding: past [`FILES_KEPT`] waiting files, a zone waits for one purge
//! of everything instead, however many more are asked for. Nor do they hold up the reading of what
//! zones spend, which writes to the same records: whatever is asked for at once is one write
//! ([`Asked`]).
//!
//! **Each goes out a second time, a minute later.** An answer read before the change can still be on
//! its way to the CDN when the first purge gets there, and would be cached after it.

use super::cdn_mark::lock;
use super::*;
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

const FILES_KEPT: usize = 64;
/// Longer than an answer stays in the buffers between here and the CDN once we have handed it on.
const AGAIN_AFTER_SECS: u64 = 60;
/// Longer than any object key once encoded.
const LONGEST_PATH: usize = 4096;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdnPurges {
    /// Numbers the requests, so that finishing one doesn't take a later one for the same file off.
    next: u64,
    #[serde(default)]
    all: Option<u64>,
    #[serde(default)]
    files: BTreeMap<String, u64>,
    /// The second round.
    #[serde(default)]
    all_again: Option<Again>,
    #[serde(default)]
    files_again: BTreeMap<String, Again>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Again {
    n: u64,
    due: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdnPurge {
    Everything,
    /// The path as visitors send it, percent-encoded.
    File(String),
}

/// Purges asked for that aren't on record yet. Whoever has the turn writes them all, so however many
/// ask, one of them at a time queues for the records.
#[derive(Default)]
pub(super) struct Asked {
    waiting: Mutex<Vec<Arc<Ask>>>,
    turn: Mutex<()>,
}

struct Ask {
    project_id: String,
    what: CdnPurge,
    /// Once written: whether the project has a zone.
    done: OnceLock<std::result::Result<bool, String>>,
}

impl CdnPurges {
    fn add(&mut self, what: CdnPurge, now: u64) {
        self.next += 1;
        let again = Again {
            n: self.next,
            due: now.saturating_add(AGAIN_AFTER_SECS),
        };
        match &what {
            CdnPurge::File(p) if p.len() <= LONGEST_PATH && self.files_again.len() < FILES_KEPT => {
                self.files_again.insert(p.clone(), again);
            }
            _ => {
                self.all_again = Some(again);
                self.files_again.clear();
            }
        }
        self.next += 1;
        match what {
            CdnPurge::File(p) if self.all.is_none() && p.len() <= LONGEST_PATH => {
                self.files.insert(p, self.next);
                if self.files.len() > FILES_KEPT {
                    self.add(CdnPurge::Everything, now);
                }
            }
            // Asked for after a purge of everything that hasn't gone out: that one covers it, if
            // it goes out later than now.
            _ => {
                self.all = Some(self.next);
                self.files.clear();
            }
        }
    }

    /// The next to do, with its number.
    fn first(&self) -> Option<(CdnPurge, u64)> {
        match self.all {
            Some(n) => Some((CdnPurge::Everything, n)),
            None => self
                .files
                .iter()
                .min_by_key(|(_, n)| **n)
                .map(|(p, n)| (CdnPurge::File(p.clone()), *n)),
        }
    }

    /// The next of the second round, if it is time.
    fn again(&self, now: u64) -> Option<(CdnPurge, u64)> {
        let all = self.all_again.map(|a| (CdnPurge::Everything, a));
        let files = (self.files_again.iter()).map(|(p, a)| (CdnPurge::File(p.clone()), *a));
        all.into_iter()
            .chain(files)
            .filter(|(_, a)| a.due <= now)
            .min_by_key(|(_, a)| a.n)
            .map(|(what, a)| (what, a.n))
    }

    fn done(&mut self, n: u64) {
        self.all.take_if(|of| *of == n);
        self.files.retain(|_, of| *of != n);
        self.all_again.take_if(|a| a.n == n);
        self.files_again.retain(|_, a| a.n != n);
    }
}

fn row_in(
    t: &impl ReadableTable<&'static str, &'static [u8]>,
    key: &str,
) -> Result<Option<CdnPurges>> {
    let v = t.get(key)?;
    v.map(|v| serde_json::from_slice(v.value()).context("a CDN purge row can't be read"))
        .transpose()
}

pub(super) fn add_in(txn: &redb::WriteTransaction, zone_id: u64, what: CdnPurge) -> Result<()> {
    let key = format!("{zone_id:020}");
    let mut t = txn.open_table(CDN_PURGES)?;
    let mut row = row_in(&t, &key)?.unwrap_or_default();
    row.add(what, crate::auth::timestamp());
    t.insert(key.as_str(), serde_json::to_vec(&row)?.as_slice())?;
    Ok(())
}

/// Forget rows that can't be read. Only where everything is purged after it.
pub(super) fn drop_damaged_in(txn: &redb::WriteTransaction) -> Result<()> {
    let ok = |v: &[u8]| serde_json::from_slice::<CdnPurges>(v).is_ok();
    txn.open_table(CDN_PURGES)?.retain(|_, v| ok(v))?;
    Ok(())
}

/// Everything, in every zone that is somebody's.
pub(super) fn everything_in(txn: &redb::WriteTransaction) -> Result<()> {
    let zones: Vec<u64> = txn
        .open_table(CDN_ZONE_OF_PROJECT)?
        .iter()?
        .map(|e| Ok(e?.1.value()))
        .collect::<Result<_>>()?;
    for z in zones {
        add_in(txn, z, CdnPurge::Everything)?;
    }
    Ok(())
}

impl Store {
    /// Note a purge for `project_id`'s zone. `false`: it has none, so nothing is cached.
    pub fn cdn_add_purge(&self, project_id: &str, what: CdnPurge) -> Result<bool> {
        // Most projects have none: don't make each file write wait for the store's writer.
        if !self.cdn_has_zone(project_id)? {
            return Ok(false);
        }
        self.cdn_fetches.outdate(project_id, &what);
        let ask = Arc::new(Ask {
            project_id: project_id.into(),
            what,
            done: OnceLock::new(),
        });
        lock(&self.cdn_asked.waiting).push(ask.clone());
        let turn = lock(&self.cdn_asked.turn);
        // Unless whoever had the turn before did this one too.
        if ask.done.get().is_none() {
            let asks = std::mem::take(&mut *lock(&self.cdn_asked.waiting));
            match self.cdn_write_purges(&asks) {
                Ok(all) => {
                    for (ask, done) in asks.iter().zip(all) {
                        let _ = ask.done.set(done.map_err(|e| format!("{e:#}")));
                    }
                }
                Err(e) => {
                    for ask in &asks {
                        let _ = ask.done.set(Err(format!("{e:#}")));
                    }
                }
            }
        }
        drop(turn);
        match ask.done.get() {
            Some(Ok(has_zone)) => {
                self.cdn_fetches.purges.notify_one();
                Ok(*has_zone)
            }
            Some(Err(e)) => anyhow::bail!("{e}"),
            None => anyhow::bail!("writing down purges broke off"),
        }
    }

    pub(super) fn cdn_has_zone(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_read()?;
        let of = txn.open_table(CDN_ZONE_OF_PROJECT)?;
        Ok(of.get(project_id)?.is_some())
    }

    /// In one transaction. A damaged row fails its own project's alone.
    fn cdn_write_purges(&self, asks: &[Arc<Ask>]) -> Result<Vec<Result<bool>>> {
        let txn = self.cdn_write()?;
        let mut done = Vec::new();
        for ask in asks {
            let zone = txn
                .open_table(CDN_ZONE_OF_PROJECT)?
                .get(ask.project_id.as_str())?
                .map(|v| v.value());
            done.push(match zone {
                Some(zone) => add_in(&txn, zone, ask.what.clone()).map(|()| true),
                None => Ok(false),
            });
        }
        if done.iter().any(|d| matches!(d, Ok(true))) {
            txn.commit()?;
        }
        Ok(done)
    }

    /// For each zone with something to purge: the next of it, and its number. A damaged row holds
    /// up its own zone's purges alone, and is reported each time.
    pub fn cdn_next_purges(&self, now: u64) -> Result<Vec<(u64, CdnPurge, u64)>> {
        let txn = self.db.begin_read()?;
        let mut out = Vec::new();
        for e in txn.open_table(CDN_PURGES)?.iter()? {
            let (k, v) = e?;
            let (Ok(zone), Ok(row)) = (
                k.value().parse(),
                serde_json::from_slice::<CdnPurges>(v.value()),
            ) else {
                tracing::error!(
                    zone = k.value(),
                    "cdn: ALARM: a zone's purges can't be read; \
                    deleted files may still be served from it"
                );
                continue;
            };
            if let Some((what, n)) = row.first().or_else(|| row.again(now)) {
                out.push((zone, what, n));
            }
        }
        Ok(out)
    }

    /// The number of the latest purge asked for in `zone_id`, if any hasn't gone out.
    pub fn cdn_purges_upto(&self, zone_id: u64) -> Result<Option<u64>> {
        let txn = self.db.begin_read()?;
        let row = row_in(&txn.open_table(CDN_PURGES)?, &format!("{zone_id:020}"))?;
        Ok(row.filter(|r| r.first().is_some()).map(|r| r.next))
    }

    /// The whole zone was purged after request `n` was on record. The second round is still to come.
    pub fn cdn_purges_done_upto(&self, zone_id: u64, n: u64) -> Result<()> {
        self.cdn_change_purges(zone_id, |row| {
            row.all = row.all.filter(|of| *of > n);
            row.files.retain(|_, of| *of > n);
        })
    }

    pub fn cdn_purge_done(&self, zone_id: u64, n: u64) -> Result<()> {
        self.cdn_change_purges(zone_id, |row| row.done(n))
    }

    fn cdn_change_purges(&self, zone_id: u64, f: impl FnOnce(&mut CdnPurges)) -> Result<()> {
        let key = format!("{zone_id:020}");
        let txn = self.cdn_write()?;
        {
            let mut t = txn.open_table(CDN_PURGES)?;
            let Some(mut row) = row_in(&t, &key)? else {
                return Ok(());
            };
            f(&mut row);
            // The row stays, or the numbers would start again under a purge still going out.
            t.insert(key.as_str(), serde_json::to_vec(&row)?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Whether anything asked for `project_id` hasn't gone out yet.
    pub fn cdn_purges_waiting(&self, project_id: &str) -> Result<bool> {
        let Some((zone, _)) = self.cdn_zone_of(project_id)? else {
            return Ok(false);
        };
        Ok(self.cdn_purges_upto(zone)?.is_some())
    }
}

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
//! its way to the CDN when the first purge gets there, and would be cached after it. However much a
//! tenant goes on writing, that second one comes: one that waits is never put off ([`Second`]), and the two rounds take turns by when they were asked for.
//!
//! The second is on record already before the change ([`Store::cdn_file_changing`]), so that one
//! which is stored, but whose first purge is lost with the server, is purged all the same.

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
    all_again: Option<Second>,
    #[serde(default)]
    files_again: BTreeMap<String, Second>,
}

/// A second purge that waits, and one more for whatever was asked after it. The first keeps its
/// time: a tenant who never stops writing, or trying to, could otherwise put off for ever the purge
/// of a file closed or deleted long ago.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Second {
    next: Again,
    #[serde(default)]
    later: Option<Again>,
}

impl Second {
    fn after(waits: Option<Self>, asked: Again) -> Self {
        match waits {
            Some(s) => Self {
                next: s.next,
                later: Some(asked),
            },
            None => Self {
                next: asked,
                later: None,
            },
        }
    }

    /// What is left once `n` has gone out.
    fn without(self, n: u64) -> Option<Self> {
        match self.next.n == n {
            true => self.later.map(|a| Self::after(None, a)),
            false => Some(self),
        }
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Round {
    Both,
    /// The change is still to come.
    SecondAlone,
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
    when: Round,
    /// Once written: whether the project has a zone.
    done: OnceLock<std::result::Result<bool, String>>,
}

impl CdnPurges {
    /// The second round of `what`: at least a minute from now.
    fn add_again(&mut self, what: &CdnPurge, now: u64) {
        self.next += 1;
        let again = Again {
            n: self.next,
            due: now.saturating_add(AGAIN_AFTER_SECS),
        };
        match what {
            CdnPurge::File(p) if p.len() <= LONGEST_PATH && self.files_again.len() < FILES_KEPT => {
                let waits = self.files_again.get(p).copied();
                self.files_again
                    .insert(p.clone(), Second::after(waits, again));
            }
            _ => {
                self.all_again = Some(Second::after(self.all_again, again));
                self.files_again.clear();
            }
        }
    }

    fn add(&mut self, what: CdnPurge, now: u64) {
        self.add_again(&what, now);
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

    /// The next to do, with its number. One of everything first, which does for all others; then
    /// whichever was asked for first, so that new files don't hold back a second round that is due.
    fn next_up(&self, now: u64) -> Option<(CdnPurge, u64)> {
        let first = self.first();
        if self.all.is_some() {
            return first;
        }
        let both = first.into_iter().chain(self.again(now));
        both.min_by_key(|(_, n)| *n)
    }

    /// The next of the first round.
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
        let all = self.all_again.map(|s| (CdnPurge::Everything, s.next));
        let files = (self.files_again.iter()).map(|(p, s)| (CdnPurge::File(p.clone()), s.next));
        all.into_iter()
            .chain(files)
            .filter(|(_, a)| a.due <= now)
            .min_by_key(|(_, a)| a.n)
            .map(|(what, a)| (what, a.n))
    }

    fn done(&mut self, n: u64) {
        self.all.take_if(|of| *of == n);
        self.files.retain(|_, of| *of != n);
        self.all_again = self.all_again.and_then(|s| s.without(n));
        self.files_again.retain(|_, s| match s.without(n) {
            Some(left) => {
                *s = left;
                true
            }
            None => false,
        });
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
    change_in(txn, zone_id, |row, now| row.add(what, now))
}

fn change_in(
    txn: &redb::WriteTransaction,
    zone_id: u64,
    f: impl FnOnce(&mut CdnPurges, u64),
) -> Result<()> {
    let key = format!("{zone_id:020}");
    let mut t = txn.open_table(CDN_PURGES)?;
    let now = crate::auth::timestamp();
    // What a damaged one asked for isn't known, and everything covers it. Its numbers begin above
    // any it can have given out, as one of those may be under way.
    let mut row = row_in(&t, &key).unwrap_or_else(|e| {
        tracing::error!(
            zone_id,
            "cdn: {e:#}; everything in the zone is purged instead"
        );
        let mut all = CdnPurges {
            next: now,
            ..Default::default()
        };
        all.add(CdnPurge::Everything, now);
        Some(all)
    });
    f(row.get_or_insert_default(), now);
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
        self.cdn_ask(project_id, what, Round::Both)
    }

    /// [`Store::cdn_add_purge`]'s second round alone, for a change about to be made.
    pub(super) fn cdn_add_second_purge(&self, project_id: &str, what: CdnPurge) -> Result<()> {
        self.cdn_ask(project_id, what, Round::SecondAlone).map(drop)
    }

    fn cdn_ask(&self, project_id: &str, what: CdnPurge, when: Round) -> Result<bool> {
        let ask = Arc::new(Ask {
            project_id: project_id.into(),
            what,
            when,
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

    /// In one transaction.
    fn cdn_write_purges(&self, asks: &[Arc<Ask>]) -> Result<Vec<Result<bool>>> {
        let txn = self.cdn_write()?;
        let mut done = Vec::new();
        for ask in asks {
            let zone = txn
                .open_table(CDN_ZONE_OF_PROJECT)?
                .get(ask.project_id.as_str())?
                .map(|v| v.value());
            done.push(match zone {
                Some(zone) => change_in(&txn, zone, |row, now| match ask.when {
                    Round::Both => row.add(ask.what.clone(), now),
                    Round::SecondAlone => row.add_again(&ask.what, now),
                })
                .map(|()| true),
                None => Ok(false),
            });
        }
        if done.iter().any(|d| matches!(d, Ok(true))) {
            txn.commit()?;
        }
        Ok(done)
    }

    /// Purge everything in a zone whose row can't be read.
    fn cdn_mend_purges(&self) -> Result<()> {
        let mut bad: Vec<u64> = Vec::new();
        for e in (self.db.begin_read()?.open_table(CDN_PURGES)?).iter()? {
            let (k, v) = e?;
            if serde_json::from_slice::<CdnPurges>(v.value()).is_err() {
                bad.extend(k.value().parse::<u64>());
            }
        }
        if bad.is_empty() {
            return Ok(());
        }
        let txn = self.cdn_write()?;
        for zone in bad {
            change_in(&txn, zone, |_, _| {})?;
        }
        txn.commit()
    }

    /// For each zone with something to purge: the next of it, and its number. A row that is damaged
    /// all the same holds up its own zone's purges alone, and is reported each time.
    pub fn cdn_next_purges(&self, now: u64) -> Result<Vec<(u64, CdnPurge, u64)>> {
        self.cdn_mend_purges()?;
        let txn = self.db.begin_read()?;
        let mut out = Vec::new();
        for e in txn.open_table(CDN_PURGES)?.iter()? {
            let (k, v) = e?;
            let (Ok(zone), Ok(row)) = (
                k.value().parse(),
                serde_json::from_slice::<CdnPurges>(v.value()),
            ) else {
                self.cdn_alarm(CdnAlarm::PurgesUnread);
                tracing::error!(
                    zone = k.value(),
                    "cdn: ALARM: a zone's purges can't be read; \
                    deleted files may still be served from it"
                );
                continue;
            };
            if let Some((what, n)) = row.next_up(now) {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A file closed while its last bytes were on their way to the CDN stays public until the second
    /// purge, so its owner's other writes must not put that off.
    #[test]
    fn a_second_purge_comes_however_much_is_written_meanwhile() {
        let mut row = CdnPurges::default();
        row.add(CdnPurge::Everything, 1000);
        let mut whole = Vec::new();
        for now in 1000..1300 {
            // More files a minute than are kept, and few enough for the first round to keep up.
            for f in 0..2 {
                row.add(CdnPurge::File(format!("/{now}/{f}")), now);
            }
            for _ in 0..3 {
                let Some((what, n)) = row.next_up(now) else {
                    break;
                };
                if what == CdnPurge::Everything {
                    whole.push(now);
                }
                row.done(n);
            }
        }
        // The first round's, then the second's.
        assert_eq!(whole[..2], [1000, 1060]);
        assert!(whole.windows(2).all(|w| w[1] - w[0] <= 120), "{whole:?}");

        // Nor do changes to the deleted file that are asked for and then fail.
        let (mut row, file) = (CdnPurges::default(), CdnPurge::File("/x".into()));
        row.add(file.clone(), 1000);
        let (_, n) = row.next_up(1000).unwrap();
        row.done(n);
        for now in 1001..=1060 {
            assert_eq!(row.next_up(now - 1), None);
            row.add_again(&file, now);
        }
        assert_eq!(row.next_up(1060).unwrap().0, file);
    }
}

//! Which copies are still at the provider, as far as the keeper's reports say. The server can't
//! delete there and doesn't look, so its rows outlive the copies.
//!
//! - **What may be gone is not counted as there** ([`BackupCopy::is_kept`]): not as an item's last
//!   good copy, not as its newest, not as one to restore unasked.
//! - **Nor is it called gone** until a report says so ([`Absence`]); and a copy the keeper has seen
//!   since is there again, whatever was said before.
//! - **What a report doesn't say changes nothing**: with no list of files, or for a copy sent since
//!   that run began.
//! - **But good is only what the last whole report calls good.** It has a verdict on every nightly copy
//!   it can vouch for; one it leaves out is unchecked again, until a report says more. A report that
//!   couldn't see everything proves nothing by leaving one out: it stays good, but not for long
//!   ([`still_good`]).

use super::*;
use jkbase_backup::report::{CopyName, FileIds, KeeperReport};
use jkbase_seal::ObjectId;
use std::collections::{HashMap, HashSet};

/// How long a good copy stays good while reports that couldn't see everything leave it out. The
/// keeper runs daily, so a fault of a day or two takes nothing back, and a copy really missing is
/// good for three days more, and until the next report: no longer than a silent keeper goes untold.
pub const DOUBT_SECS: u64 = 3 * DAY_SECS;

/// Whether a good copy is still good after the report of the run at `run_unix`, which left it out
/// without having seen everything, as all have since the one at `since_unix`. A clock
/// set back by as much ends it too.
pub fn still_good(since_unix: u64, run_unix: u64) -> bool {
    run_unix.abs_diff(since_unix) < DOUBT_SECS
}

/// Why a copy doesn't count as there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Absence {
    /// The keeper said it would delete it, or tried to and got no clear answer.
    MayBeGone,
    /// Its main file isn't there, or may not be. Its record may be.
    FileMissing,
    /// It was deleted.
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyAbsent {
    pub why: Absence,
    /// The run that said so first.
    pub since_unix: u64,
    /// And the last to say so: a check since then that found the copy good read its files.
    pub said_unix: u64,
}

impl BackupCopy {
    /// Whether it should still be at the provider at `now`: the keeper keeps an item's last
    /// good nightly copy, but an hourly one goes when its lock ends, whatever came after it.
    pub fn is_kept(&self, now: u64) -> bool {
        self.absent.is_none()
            && (self.schedule == CopySchedule::Nightly
                || now.saturating_sub(self.sent_unix) < HOURLY_LOCK_DAYS * DAY_SECS)
    }

    /// Since when it is known not to be relied on: found bad, or not there. A new one is due then.
    pub fn unfit_since(&self) -> Option<u64> {
        let bad = self.verdict.filter(|v| !v.good).map(|v| v.checked_unix);
        let absent = self.absent.map(|a| a.since_unix);
        bad.into_iter().chain(absent).min()
    }
}

/// What one report says of copies being there, and of which it says nothing any more.
struct Said<'a> {
    report: &'a KeeperReport,
    gone: HashSet<&'a CopyName>,
    may_be: HashSet<&'a CopyName>,
    /// Those with a verdict: they were listed. With when they were last found good, if they were.
    seen: HashMap<&'a CopyName, Option<u64>>,
}

impl<'a> Said<'a> {
    fn of(report: &'a KeeperReport) -> Self {
        Self {
            report,
            gone: report.gone_copies.iter().collect(),
            may_be: report.deleting.copies.iter().collect(),
            seen: { report.verdicts.iter() }
                .map(|v| (&v.copy, v.good.then_some(v.checked_unix)))
                .collect(),
        }
    }

    /// What `c` is after this report: whether it is there, what is known of it, and since when that
    /// is in doubt.
    fn after(&self, c: &BackupCopy) -> (Option<CopyAbsent>, Option<CopyVerdict>, Option<u64>) {
        let name = CopyName {
            record: c.record.name.clone(),
            version_id: c.record.version_id.clone(),
        };
        let seen = self.seen.get(&name);
        // Only nightly copies are checked.
        let left_out = c.schedule == CopySchedule::Nightly && seen.is_none();
        let absent = self.absent(c, &name, seen.copied());
        if !(left_out && c.verdict.is_some_and(|v| v.good)) {
            return (absent, c.verdict, None);
        }
        let run = self.report.run_unix;
        let since = c.doubt_unix.unwrap_or(run);
        let unseen = self.report.kept.is_none() && absent.is_none();
        match unseen && still_good(since, run) {
            true => (absent, c.verdict, Some(since)),
            false => (absent, None, None),
        }
    }

    fn absent(
        &self,
        c: &BackupCopy,
        name: &CopyName,
        seen: Option<Option<u64>>,
    ) -> Option<CopyAbsent> {
        let run = self.report.run_unix;
        let say = |why| {
            Some(CopyAbsent {
                why,
                since_unix: c.absent.map_or(run, |a| a.since_unix),
                said_unix: run,
            })
        };
        if self.gone.contains(name) {
            return say(Absence::Gone);
        }
        let file = self.main_file(c);
        let missing = c.absent.filter(|a| a.why == Absence::FileMissing);
        if self.may_be.contains(name) {
            // The file is what the next run may still not see, so that is what stays noted.
            return say(missing.map_or(Absence::MayBeGone, |a| a.why));
        }
        if file == Some(false) {
            return match c.absent {
                Some(a) if a.why != Absence::FileMissing && seen.is_none() => c.absent,
                _ => say(Absence::FileMissing),
            };
        }
        let read_since = |a: CopyAbsent| seen.flatten().is_some_and(|good| good > a.said_unix);
        match missing {
            Some(a) if file == Some(true) || read_since(a) => None,
            Some(_) => c.absent,
            None => c.absent.filter(|_| seen.is_none()),
        }
    }

    /// Whether `c`'s main file is there for sure, or isn't or may not be; `None` if this says
    /// nothing of it. A row without [`BackupCopy::main`] names no file to look for: that one was
    /// lost shows only in the copy's verdict.
    fn main_file(&self, c: &BackupCopy) -> Option<bool> {
        let r = self.report;
        let id = ObjectId::from_hex(&c.main.as_ref()?.file_id).ok()?;
        let nightly = c.schedule == CopySchedule::Nightly;
        let went: [&FileIds; 2] = match nightly {
            true => [&r.gone, &r.deleting.files],
            false => [&r.gone_hourly, &r.deleting.hourly_files],
        };
        if went.iter().any(|ids| ids.contains(&id)) {
            return Some(false);
        }
        let listed = r.listed.as_ref().filter(|_| nightly)?;
        // Only what was there when the run began can be missed.
        let old = c.sent_unix.saturating_add(CLOCK_SLACK_SECS) < r.run_unix;
        match listed.contains(&id) {
            true => Some(true),
            false => old.then_some(false),
        }
    }
}

impl Store {
    /// Note what `report` says of each copy being there, and which it no longer calls good. All of
    /// it or, on an error, nothing; the same report again changes nothing. A row that can't be read
    /// is passed over, and logged: whoever asks for its item's copies gets an error, not one less
    /// (P0-CAT-3). Returns how many copies changed.
    pub fn record_copies_there(&self, report: &KeeperReport) -> Result<usize> {
        let said = Said::of(report);
        let mut changed = Vec::new();
        {
            let txn = self.db.begin_read()?;
            for entry in txn.open_table(BACKUP_COPIES)?.iter()? {
                let (k, v) = entry?;
                match serde_json::from_slice::<BackupCopy>(v.value()) {
                    Ok(c) if said.after(&c) != (c.absent, c.verdict, c.doubt_unix) => {
                        changed.push(k.value().to_string())
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!(copy = k.value(), error = %e, "a backup copy's row can't be read")
                    }
                }
            }
        }
        if changed.is_empty() {
            return Ok(0);
        }
        let txn = self.db.begin_write()?;
        {
            let mut copies = txn.open_table(BACKUP_COPIES)?;
            for key in &changed {
                let row = copies.get(key.as_str())?.map(|v| v.value().to_vec());
                let Some(row) = row else { continue };
                let mut copy: BackupCopy = serde_json::from_slice(&row)?;
                (copy.absent, copy.verdict, copy.doubt_unix) = said.after(&copy);
                copies.insert(key.as_str(), serde_json::to_vec(&copy)?.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(changed.len())
    }
}

//! What the server remembers of the keeper's reports (docs/cold-storage-tier-design.md, "What the
//! keeper trusts"): one row, [`KeeperState`]. It outlives restarts, so neither the order of the
//! reports nor how long there has been none starts anew with the process; and it is in every
//! control-store copy, so a restored host refuses the reports it had already taken.

use super::backup_verdict::record_in;
use super::*;
use jkbase_backup::report::{Alert, Deletion, Email, Kept};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::backup_status::Went;
use std::collections::BTreeMap;

const ROW: &str = "state";

/// Everything the job remembers of the keeper.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeeperState {
    /// The signing key the rest came under, and since when it is the configured one: another
    /// key's reports are numbered anew, and count as none yet.
    pub key: Option<String>,
    pub on_since: u64,
    pub last: Option<TakenReport>,
    /// Emails about large deletions, with when each came in.
    pub emails: Vec<(u64, u64, Email)>,
    /// Since when each thing that should be backed up was seen to have no copy at all.
    pub uncopied: BTreeMap<String, u64>,
    /// When the newest good control-store copy still there was checked; and the newest of all, if
    /// that is bad.
    pub control_good_unix: Option<u64>,
    pub control_bad_unix: Option<u64>,
    /// Which version that good one is (`None` in a row from before it was kept), and the first of
    /// the reports in a row that left it out and couldn't see everything ([`still_good`]).
    pub control_good_version: Option<String>,
    pub control_doubt_unix: Option<u64>,
    /// The control-store copy sent last, once a report has said anything of it.
    pub control_newest: Option<NewestControl>,
    /// The run before the last report's couldn't save its notes, so what it found is found again.
    #[serde(default)]
    pub found_again: bool,
}

/// What the reports say of the control-store copy sent last. If it is gone this stays until the next
/// run's report, though another was sent: the check outside looks only once a day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewestControl {
    pub version_id: String,
    pub absent: Option<CopyAbsent>,
}

/// The last report taken, without its lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakenReport {
    pub seq: u64,
    pub run_unix: u64,
    pub received_unix: u64,
    pub deletion: Deletion,
    pub kept: Option<Kept>,
    /// What went, and what may have: with anything there the run was going to delete it, was cut
    /// off, or got no clear answer.
    pub gone: Went,
    pub deleting: Went,
    /// The first of them, and how many more there were.
    pub alerts: Vec<Alert>,
    pub alerts_left_out: u64,
    /// The keeper couldn't save its notes, or hasn't been able to count anew since.
    #[serde(default)]
    pub notes_unsaved: bool,
}

/// One verdict to record: a copy's record, its version, whether it is good, and when it was checked.
pub type VerdictRow<'a> = (&'a str, &'a str, bool, u64);

impl Store {
    pub fn keeper_state(&self) -> Result<KeeperState> {
        let txn = self.db.begin_read()?;
        Ok(match txn.open_table(KEEPER_STATE)?.get(ROW)? {
            Some(v) => serde_json::from_slice(v.value())?,
            None => KeeperState::default(),
        })
    }

    pub fn put_keeper_state(&self, state: &KeeperState) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(KEEPER_STATE)?
            .insert(ROW, serde_json::to_vec(state)?.as_slice())?;
        txn.commit()?;
        Ok(())
    }

    /// [`Self::record_copy_verdict`] for each of `rows`, in one transaction: a report has one for
    /// every copy kept, nearly all of them known. Any error records none of them.
    pub fn record_copy_verdicts(&self, rows: &[VerdictRow<'_>]) -> Result<Vec<VerdictOutcome>> {
        let txn = self.db.begin_write()?;
        let mut out = Vec::with_capacity(rows.len());
        for (record, version, good, checked) in rows {
            out.push(record_in(&txn, record, version, *good, *checked)?);
        }
        if out.contains(&VerdictOutcome::Recorded) {
            txn.commit()?;
        }
        Ok(out)
    }

    /// `item`'s nightly copy taken last of those still there that the keeper checked (`good_only`:
    /// and found good).
    pub fn newest_checked_copy(
        &self,
        item: &ItemId,
        good_only: bool,
        now: u64,
    ) -> Result<Option<BackupCopy>> {
        self.newest_copy(item, now, |c| {
            c.schedule == CopySchedule::Nightly
                && c.is_kept(now)
                && c.verdict.is_some_and(|v| v.good || !good_only)
        })
    }

    /// When the newest off-host copy of `project`'s database was found bad or no longer there, if
    /// it was: a new one is due then.
    pub fn db_copy_found_bad(&self, project: &Project, now: u64) -> Result<Option<u64>> {
        for (id, item) in self.live_backup_items(project)? {
            if item.kind != ItemKind::Database {
                continue;
            }
            let newest = self.latest_backup_copy(&id, Some(CopySchedule::Nightly), now)?;
            let unfit = newest.and_then(|c| c.unfit_since());
            if let Some(since) = unfit.filter(|t| !is_to_come(*t, now)) {
                return Ok(Some(since));
            }
        }
        Ok(None)
    }
}

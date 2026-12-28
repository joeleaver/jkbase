//! The keeper's verdicts on copies (docs/cold-storage-tier-design.md, "What the keeper trusts").
//!
//! A good verdict on a Files copy confirms its index sequence, and a confirmed sequence lets the
//! slow tier free local segments: a verdict that lands on the wrong thing loses data. So it is
//! accepted only for a copy we recorded, of an item still live, of the project incarnation that
//! is registered now, and sent Nightly (hourly copies are never checked). The sequence
//! confirmed is the one the catalogue row holds, never one taken from the report. Checking
//! the verdict's signature is the caller's job, before it gets here.

use super::*;

/// What the keeper found when it checked a copy. How far it looked is in facts of their own, never in its
/// words, which may quote a guest; a row or a report from before them has neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyVerdict {
    pub good: bool,
    pub checked_unix: u64,
    /// Of a good mail copy: the newest changes may not be in it, nobody can say how many.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub newest_may_be_missing: bool,
    /// Of a good mail copy: the whole store was read, not the letters alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole_store: bool,
}

impl CopyVerdict {
    /// With nothing said of how far the check went.
    pub fn new(good: bool, checked_unix: u64) -> Self {
        Self {
            good,
            checked_unix,
            newest_may_be_missing: false,
            whole_store: false,
        }
    }
}

/// What [`Store::record_copy_verdicts`] did with one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictOutcome {
    Recorded,
    /// No copy with that record name and version.
    UnknownCopy,
    /// The item was retired (its project or thing deleted).
    Retired,
    /// The item belongs to an incarnation of the project that is no longer registered.
    StaleGeneration,
    /// An hourly copy: never checked, so never confirms.
    NotNightly,
    /// Good, of a copy that isn't there whole, or may not be ([`BackupCopy::absent`]).
    NotThere,
    /// The same verdict, or one checked later, is already recorded.
    Superseded,
}

impl Store {
    /// [`Self::record_copy_verdicts`] of one, that says no more than whether it is good.
    #[cfg(any(test, feature = "test-support"))]
    pub fn record_copy_verdict(
        &self,
        record_name: &str,
        version_id: &str,
        good: bool,
        checked_unix: u64,
    ) -> Result<VerdictOutcome> {
        let verdict = CopyVerdict::new(good, checked_unix);
        let all = self.record_copy_verdicts(&[(record_name, version_id, verdict)])?;
        Ok(all[0])
    }
}

/// Record `verdict` on the copy whose record is `record_name` at `version_id`. For a good Files copy, also
/// confirm the catalogue row's `index_seq` in the same transaction. Anything refused writes nothing.
pub(super) fn record_in(
    txn: &redb::WriteTransaction,
    record_name: &str,
    version_id: &str,
    verdict: CopyVerdict,
) -> Result<VerdictOutcome> {
    let good = verdict.good;
    let Some(key) = txn
        .open_table(BACKUP_COPIES_BY_RECORD)?
        .get(record_name)?
        .map(|v| String::from_utf8(v.value().to_vec()))
        .transpose()?
    else {
        return Ok(VerdictOutcome::UnknownCopy);
    };
    let mut copies = txn.open_table(BACKUP_COPIES)?;
    let Some(mut copy) = copies
        .get(key.as_str())?
        .map(|v| serde_json::from_slice::<BackupCopy>(v.value()))
        .transpose()?
    else {
        return Ok(VerdictOutcome::UnknownCopy);
    };
    if copy.record.name != record_name || copy.record.version_id != version_id {
        return Ok(VerdictOutcome::UnknownCopy);
    }
    let item: BackupItem = match txn
        .open_table(BACKUP_ITEMS)?
        .get(copy.item.to_hex().as_str())?
    {
        Some(v) => serde_json::from_slice(v.value())?,
        None => return Ok(VerdictOutcome::UnknownCopy),
    };
    if item.retired_unix.is_some() {
        return Ok(VerdictOutcome::Retired);
    }
    let current = match txn.open_table(PROJECTS)?.get(item.project_id.as_str())? {
        Some(v) => serde_json::from_slice::<Project>(v.value())?.generation,
        None => None,
    };
    if current.as_deref() != Some(item.project_generation.as_str()) {
        return Ok(VerdictOutcome::StaleGeneration);
    }
    if copy.schedule != CopySchedule::Nightly {
        return Ok(VerdictOutcome::NotNightly);
    }
    if good && copy.absent.is_some() {
        return Ok(VerdictOutcome::NotThere);
    }
    // Of one time but another mind, the keeper has seen more since: it says so of a copy it
    // checked before whose file is missing now, or how far it looked, which it didn't say before.
    // Reports come in order, so this one is the later.
    let later = |v: CopyVerdict| v.checked_unix > verdict.checked_unix;
    if copy.verdict.is_some_and(|v| later(v) || v == verdict) {
        return Ok(VerdictOutcome::Superseded);
    }
    copy.verdict = Some(verdict);
    copies.insert(key.as_str(), serde_json::to_vec(&copy)?.as_slice())?;
    if good && item.kind == jkbase_backup::ItemKind::Files {
        let seq = copy
            .index_seq
            .with_context(|| format!("Files copy {record_name} has no index seq"))?;
        index_backup::confirm_in(txn, &item.project_id, seq)?;
    }
    Ok(VerdictOutcome::Recorded)
}

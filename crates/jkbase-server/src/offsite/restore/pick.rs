//! Which copy a hand restore takes, from the catalogue: the rows are ours, so they, and never
//! the bucket's listing, say what a record is, which bucket holds it and whose it was.

use super::super::files_copy::FILES_ITEM;
use super::super::files_send::Incarnation;
use anyhow::{Context, Result, bail};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_control::store::{BackupCopy, BackupItem, CopySchedule, Store};

/// How long the hourly bucket keeps a copy (`config::HOURLY_LOCK_DAYS`): its row outlives it.
const HOURLY_LIFE_SECS: u64 = super::super::config::HOURLY_LOCK_DAYS * 24 * 60 * 60;

/// The copy to restore, and the project it goes to.
pub(super) struct Picked {
    pub(super) item: ItemId,
    pub(super) copy: BackupCopy,
    /// The project as registered now: whose the restored files become.
    pub(super) project: Incarnation,
    /// The copy was taken of this very incarnation, not of a deleted project of the same name.
    pub(super) same_project: bool,
}

/// Whether `copy`'s own files should still be at the provider at `now`.
pub(super) fn in_date(copy: &BackupCopy, now: u64) -> bool {
    copy.schedule == CopySchedule::Nightly || now.saturating_sub(copy.sent_unix) < HOURLY_LIFE_SECS
}

/// `project`'s file copies of every incarnation, oldest first, each with its item.
pub(in crate::offsite) fn copies(
    control: &Store,
    project: &str,
) -> Result<Vec<(ItemId, BackupItem, BackupCopy)>> {
    let mut out = Vec::new();
    for (id, item) in control.list_backup_items(project)? {
        if item.kind != ItemKind::Files || item.what != FILES_ITEM {
            continue;
        }
        for c in control.list_backup_copies(&id)? {
            out.push((id, item.clone(), c));
        }
    }
    out.sort_by_key(|(_, _, c)| c.taken_unix);
    Ok(out)
}

/// The copy whose record is named `record`. The project must be registered: the server removes
/// an object store no project owns at its next start. A copy of a deleted project may go only to
/// the same owner's project (P0-RST-1): a freed name can be anyone's.
pub(super) fn pick(control: &Store, project: &str, record: &str) -> Result<Picked> {
    // Before the lookup, which would say to create a project nobody can yet.
    if control.get_project_tombstone(project)?.is_some() {
        bail!("project {project}'s deletion hasn't finished; start the server and let it");
    }
    let row = control
        .get_project(project)?
        .with_context(|| format!("no project {project}: create it again first, as its owner"))?;
    let generation = control
        .project_generation(project)?
        .with_context(|| format!("project {project} has no generation"))?;
    let (item, of, copy) = copies(control, project)?
        .into_iter()
        .find(|(_, _, c)| c.record.name == record)
        .with_context(|| {
            format!("the catalogue has no files copy {record:?} of {project}; run without --record")
        })?;
    let same_project = of.project_generation == generation;
    if !same_project && (row.tenant_id.is_none() || of.tenant_id != row.tenant_id) {
        bail!("that copy is of a deleted project {project} of another owner");
    }
    Ok(Picked {
        item,
        copy,
        project: Incarnation {
            id: project.to_string(),
            generation,
            tenant: row.tenant_id,
        },
        same_project,
    })
}

/// The highest index sequence number any record or confirmation of `project` holds.
pub(in crate::offsite) fn highest_seq(control: &Store, project: &str) -> Result<u64> {
    let confirmed = control.confirmed_index_seq(project)?.unwrap_or(0);
    let copied = copies(control, project)?
        .into_iter()
        .filter_map(|(_, _, c)| c.index_seq)
        .max();
    Ok(confirmed.max(copied.unwrap_or(0)))
}

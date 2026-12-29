//! Which copy a hand restore takes, from the catalogue: the rows are ours, so they, and never
//! the bucket's listing, say what a record is, which bucket holds it and whose it was.

use super::super::files_copy::FILES_ITEM;
use super::super::files_ledger::Incarnation;
use anyhow::{Context, Result, bail};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_control::store::{Absence, BackupCopy, BackupItem, CopySchedule, Store};

/// How long the hourly bucket keeps a copy (`config::HOURLY_LOCK_DAYS`): its row outlives it.
const HOURLY_LIFE_SECS: u64 = super::super::config::HOURLY_LOCK_DAYS * 24 * 60 * 60;

/// The copy to restore, and the project it goes to.
pub(in crate::offsite) struct Picked {
    pub(in crate::offsite) item: ItemId,
    pub(in crate::offsite) kind: ItemKind,
    pub(in crate::offsite) copy: BackupCopy,
    /// The project as registered now: whose the restored data becomes.
    pub(in crate::offsite) project: Incarnation,
    /// The copy was taken of this very incarnation, not of a deleted project of the same name.
    pub(in crate::offsite) same_project: bool,
}

/// Whether `copy`'s own files should still be at the provider at `now`.
pub(super) fn in_date(copy: &BackupCopy, now: u64) -> bool {
    copy.schedule == CopySchedule::Nightly || now.saturating_sub(copy.sent_unix) < HOURLY_LIFE_SECS
}

/// What the keeper's reports say of `copy`, that it is gone before that it was good.
pub(in crate::offsite) fn checked(copy: &BackupCopy) -> &'static str {
    match (absent(copy), copy.verdict) {
        (Some(why), _) => why,
        (None, None) => "not checked",
        (None, Some(v)) if v.good => "checked good",
        (None, Some(_)) => "checked BAD",
    }
}

/// Why `copy` may not be at the provider, if the keeper gave cause to doubt it.
pub(in crate::offsite) fn absent(copy: &BackupCopy) -> Option<&'static str> {
    Some(match copy.absent?.why {
        Absence::Gone => "GONE from the provider",
        Absence::FileMissing => "GONE in part, or may be",
        Absence::MayBeGone => "may be GONE",
    })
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

/// `project` as it is registered now. It must be: the server removes what is stored for no project
/// at its next start.
pub(in crate::offsite) fn registered(control: &Store, project: &str) -> Result<Incarnation> {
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
    Ok(Incarnation {
        id: project.to_string(),
        generation,
        tenant: row.tenant_id,
    })
}

/// Whether `of` was made for a project of `tenant`'s. Nobody's is not the same as nobody's.
pub(in crate::offsite) fn same_owner(of: &BackupItem, tenant: Option<&str>) -> bool {
    tenant.is_some() && of.tenant_id.as_deref() == tenant
}

/// `copy`, of the item `of`, for `project`. One of a deleted project may go only to the same
/// owner's project (P0-RST-1): a freed name can be anyone's.
pub(in crate::offsite) fn owned(
    project: Incarnation,
    (item, of, copy): (ItemId, BackupItem, BackupCopy),
) -> Result<Picked> {
    let same_project = of.project_generation == project.generation;
    if !same_project && !same_owner(&of, project.tenant.as_deref()) {
        bail!(
            "that copy is of a deleted project {} of another owner",
            project.id
        );
    }
    Ok(Picked {
        item,
        kind: of.kind,
        copy,
        project,
        same_project,
    })
}

/// The files copy whose record is named `record`.
pub(super) fn pick(control: &Store, project: &str, record: &str) -> Result<Picked> {
    let to = registered(control, project)?;
    let found = copies(control, project)?
        .into_iter()
        .find(|(_, _, c)| c.record.name == record)
        .with_context(|| {
            format!("the catalogue has no files copy {record:?} of {project}; run without --record")
        })?;
    owned(to, found)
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

//! Which database copy to bring back, and whose database it is of: from the catalogue's rows, which
//! are ours, never from what a copy says.

use super::super::files_send::Incarnation;
use super::super::restore::pick::{Picked, owned, registered};
use anyhow::{Context, Result, bail, ensure};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_control::store::{BackupCopy, BackupItem, Store, db_item_what, is_to_come};
use std::collections::BTreeSet;

/// What the database a copy was taken of is to the project registered under its name now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Whose {
    /// The one it has.
    Current,
    /// One it had, which nobody dropped: it was lost with its machine.
    Lost,
    /// One its owner dropped.
    Dropped,
    /// One of a deleted project of the same name, perhaps somebody else's.
    Deleted,
}

pub(super) struct Found {
    pub(super) id: ItemId,
    item: BackupItem,
    pub(super) copy: BackupCopy,
    pub(super) whose: Whose,
}

impl Found {
    fn live(&self) -> bool {
        matches!(self.whose, Whose::Current | Whose::Lost)
    }

    fn bad(&self) -> bool {
        self.copy.verdict.is_some_and(|v| !v.good)
    }
}

/// `project`'s database copies of every incarnation, oldest first.
pub(super) fn copies(control: &Store, project: &str) -> Result<Vec<Found>> {
    let generation = control.project_generation(project)?;
    let current = control
        .db_incarnation(project)?
        .map(|i| db_item_what(&i.incarnation));
    let mut out = Vec::new();
    for (id, item) in control.list_backup_items(project)? {
        if item.kind != ItemKind::Database {
            continue;
        }
        let whose = if generation.as_ref() != Some(&item.project_generation) {
            Whose::Deleted
        } else if item.retired_unix.is_some() {
            Whose::Dropped
        } else if current.as_ref() == Some(&item.what) {
            Whose::Current
        } else {
            Whose::Lost
        };
        for copy in control.list_backup_copies(&id)? {
            out.push(Found {
                id,
                item: item.clone(),
                copy,
                whose,
            });
        }
    }
    out.sort_by_key(|f| f.copy.taken_unix);
    Ok(out)
}

/// The registered projects that lost a database there are copies of, by id.
pub(super) fn that_lost_one(control: &Store) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for p in control.list_projects()? {
        if lost_one(control, &p.id)? {
            out.push(p.id);
        }
    }
    out.sort();
    Ok(out)
}

/// Whether `project` lost a database there are copies of.
pub(in crate::offsite) fn lost_one(control: &Store, project: &str) -> Result<bool> {
    Ok(copies(control, project)?
        .iter()
        .any(|f| f.whose == Whose::Lost))
}

/// The copy whose record is named `record`. One that a check found bad only with `accept_bad`.
pub(super) fn by_record(
    control: &Store,
    project: &str,
    record: &str,
    accept_bad: bool,
) -> Result<Picked> {
    let to = registered(control, project)?;
    let found = copies(control, project)?
        .into_iter()
        .find(|f| f.copy.record.name == record)
        .with_context(|| {
            format!(
                "the catalogue has no database copy {record:?} of {project}; run without --record \
                 for the list"
            )
        })?;
    ensure!(
        accept_bad || !found.bad(),
        "that copy was checked and found BAD: choose another, or add --accept-bad to try it anyway"
    );
    picked(to, found)
}

/// The newest copy to be had without a choice.
pub(super) struct Newest {
    pub(super) picked: Picked,
    /// How many newer ones were passed over: found bad, or dated in the future.
    pub(super) passed_over: usize,
}

/// The newest good or unchecked copy of the project's one database: with `lost`, of the one it
/// lost; else of whichever it has or lost. Not of a dropped one, and if there are two to choose
/// between, the operator must: the newer may be the empty one of a machine that ran in between.
pub(super) fn newest(control: &Store, project: &str, lost: bool, now: u64) -> Result<Newest> {
    let to = registered(control, project)?;
    let mut found = copies(control, project)?;
    found.retain(|f| {
        if lost {
            f.whose == Whose::Lost
        } else {
            f.live()
        }
    });
    let databases: BTreeSet<_> = found.iter().map(|f| f.id.to_string()).collect();
    match databases.len() {
        0 => bail!(
            "the catalogue has no copy of a database that {project} has or lost; run without \
             --newest for a list of all there are"
        ),
        1 => {}
        n => bail!(
            "there are copies of {n} databases of {project}: list them \
             (jkbase-server restore-db --project {project}) and choose one with --record"
        ),
    }
    let mut passed_over = 0;
    while let Some(f) = found.pop() {
        if f.bad() || is_to_come(f.copy.taken_unix, now) {
            passed_over += 1;
            continue;
        }
        return Ok(Newest {
            picked: picked(to, f)?,
            passed_over,
        });
    }
    bail!(
        "every copy of {project}'s database was found BAD or is dated in the future: list them \
         (jkbase-server restore-db --project {project}) and choose one with --record"
    )
}

fn picked(to: Incarnation, f: Found) -> Result<Picked> {
    owned(to, (f.id, f.item, f.copy))
}

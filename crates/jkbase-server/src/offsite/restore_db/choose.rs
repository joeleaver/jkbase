//! Which database copy to bring back, and whose database it is of: from the catalogue's rows, which
//! are ours, never from what a copy says.

use super::super::files_ledger::Incarnation;
use super::super::restore::cli::{age, utc};
use super::super::restore::pick::{Picked, absent, owned, registered, same_owner};
use super::super::restore_disk::choose::none_found_bad;
use super::super::restore_disk::mark::{self, Mark};
use anyhow::{Context, Result, bail, ensure};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_control::store::{BackupCopy, BackupItem, Store, db_item_what, is_to_come};
use std::collections::BTreeMap;
use std::path::Path;
use tracing::warn;

/// What the database a copy was taken of is to the project registered under its name now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Whose {
    /// The one it has.
    Current,
    /// One it had, which nobody dropped: it was lost with its machine.
    Lost,
    /// One its owner dropped.
    Dropped,
    /// One of a deleted project of the same name and owner.
    Deleted,
    /// One of a deleted project of the same name and another owner, who alone may have it.
    Others,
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

    /// Why it isn't taken unasked, if it isn't.
    fn unfit(&self, now: u64) -> Option<&'static str> {
        if self.bad() {
            Some("found BAD")
        } else if let Some(why) = absent(&self.copy) {
            Some(why)
        } else if is_to_come(self.copy.taken_unix, now) {
            Some("dated in the future")
        } else {
            None
        }
    }
}

/// `project`'s database copies of every incarnation, oldest first.
pub(super) fn copies(control: &Store, project: &str) -> Result<Vec<Found>> {
    let generation = control.project_generation(project)?;
    let tenant = control.get_project(project)?.and_then(|p| p.tenant_id);
    let current = control
        .db_incarnation(project)?
        .map(|i| db_item_what(&i.incarnation));
    let mut out = Vec::new();
    for (id, item) in control.list_backup_items(project)? {
        if item.kind != ItemKind::Database {
            continue;
        }
        let whose = if generation.as_ref() != Some(&item.project_generation) {
            match same_owner(&item, tenant.as_deref()) {
                true => Whose::Deleted,
                false => Whose::Others,
            }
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

/// A lost database that is back: it was on the app's disk, which `restore-disk` put here.
pub(super) struct Back {
    pub(super) disk: Mark,
    /// The database's own copies.
    pub(super) item: ItemId,
    /// The newest fit one of them, or else the newest.
    pub(super) copy: BackupCopy,
}

/// The database `project` lost, if it surely came back with the app's disk. **Any doubt is `None`:**
/// a backup that is placed for nothing changes nothing, one that is missing may be missed.
pub(super) fn came_back(
    control: &Store,
    data: &Path,
    project: &str,
    now: u64,
) -> Result<Option<Back>> {
    let disk = match mark::restored(data, control, project) {
        Ok(Some(m)) => m,
        Ok(None) => return Ok(None),
        Err(e) => {
            warn!(project, error = %format!("{e:#}"), "can't tell whether restore-disk put its disk here");
            return Ok(None);
        }
    };
    // Else it had a disk of its own, which no copy is of.
    if control.get_deployed_tier(project)?.as_deref() != Some("colocated")
        || !none_found_bad(control, project, &disk.record)?
    {
        return Ok(None);
    }
    // On the disk was the database the project had when the copy was taken: the last one begun by
    // then, whatever became of it since. An item begins with the first copy of its database, so
    // that one was there. Two of one second can't be told apart.
    let mut begun: Vec<_> = (control.list_backup_items(project)?.into_iter())
        .filter(|(_, i)| i.kind == ItemKind::Database && i.created_unix <= disk.taken_unix)
        .collect();
    begun.sort_by_key(|(_, i)| i.created_unix);
    let id = match &begun[..] {
        [.., (_, a), (_, b)] if a.created_unix == b.created_unix => return Ok(None),
        [.., (id, _)] => *id,
        [] => return Ok(None),
    };
    let mut of = copies(control, project)?;
    of.retain(|f| f.id == id && f.whose == Whose::Lost);
    if let Some(n) = of.iter().rposition(|f| f.unfit(now).is_none()) {
        of.truncate(n + 1);
    }
    Ok(of.pop().map(|f| Back {
        disk,
        item: id,
        copy: f.copy,
    }))
}

/// Whether `project` lost a database besides the one that is back.
pub(super) fn lost_another(control: &Store, project: &str, back: &Back) -> Result<bool> {
    Ok(copies(control, project)?
        .iter()
        .any(|f| f.whose == Whose::Lost && f.id != back.item))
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

/// The command line that was typed, for a message to say what to type next.
pub(super) struct Typed {
    /// The command, the machine and the keys, quoted for a shell.
    pub(super) line: String,
    /// It names a recovery key.
    pub(super) recovery_key: bool,
}

/// The newest copy to be had without a choice.
pub(super) struct Newest {
    pub(super) picked: Picked,
    /// The newer ones passed over, newest first: the record's name, and why.
    pub(super) passed_over: Vec<(String, &'static str)>,
}

/// The newest good or unchecked copy still there of the project's one database: with `lost`, of the one it
/// lost; else of whichever it has or lost. Not of a dropped one, and if there are two to choose
/// between, the operator must: the newer may be the empty one of a machine that ran in between,
/// and nothing here says whether the older was ever restored into it.
pub(super) fn newest(
    control: &Store,
    project: &str,
    lost: bool,
    now: u64,
    typed: &Typed,
) -> Result<Newest> {
    let to = registered(control, project)?;
    let command = &typed.line;
    let mut found = copies(control, project)?;
    found.retain(|f| {
        if lost {
            f.whose == Whose::Lost
        } else {
            f.live()
        }
    });
    // The last one put in for each is its newest that is fit, or else its newest.
    let mut databases: BTreeMap<String, &Found> = BTreeMap::new();
    for f in &found {
        let of = databases.entry(f.id.to_string()).or_insert(f);
        if f.unfit(now).is_none() || of.unfit(now).is_some() {
            *of = f;
        }
    }
    match databases.len() {
        0 => bail!(
            "the catalogue has no copy of a database that {project} has or lost; run without \
             --newest for a list of all there are"
        ),
        1 => {}
        n => {
            let mut each: Vec<_> = databases.into_values().collect();
            each.sort_by_key(|f| f.copy.taken_unix);
            let each: String = each
                .iter()
                .map(|f| each_command(f, project, now, typed))
                .collect();
            bail!(
                "there are copies of {n} databases of {project}, and the latest may be of an empty \
                 one. Run one of these, each for the newest copy of one:{each}\n\
                 or, for a list of all copies:\n{command} --project {project}"
            )
        }
    }
    let mut passed_over = Vec::new();
    while let Some(f) = found.pop() {
        if let Some(why) = f.unfit(now) {
            passed_over.push((f.copy.record.name, why));
            continue;
        }
        return Ok(Newest {
            picked: picked(to, f)?,
            passed_over,
        });
    }
    bail!(
        "every copy of {project}'s database was found BAD, is gone or may be, or is dated in the future: list them \
         ({command} --project {project}) and choose one with --record"
    )
}

/// What brings back `c`, with all it would be refused without.
pub(super) fn command_for(c: &BackupCopy, project: &str, typed: &Typed) -> String {
    let mut line = format!(
        "{} --project {project} --record {}",
        typed.line, c.record.name
    );
    if c.verdict.is_some_and(|v| !v.good) {
        line += " --accept-bad";
    }
    if c.main.is_none() && !typed.recovery_key {
        line += " --recovery-key-file RECOVERY_KEY_FILE";
    }
    line
}

/// The line that brings back `f`, and one to know it by.
fn each_command(f: &Found, project: &str, now: u64, typed: &Typed) -> String {
    let c = &f.copy;
    let size = c.main.as_ref().map_or_else(
        || "opens only with the recovery key".to_string(),
        |m| format!("{} bytes", m.data_size),
    );
    let unfit = f.unfit(now).map_or(String::new(), |why| format!(", {why}"));
    format!(
        "\n{}\n  taken {}, {} ago, {size}{unfit}",
        command_for(c, project, typed),
        utc(c.taken_unix),
        age(now.saturating_sub(c.taken_unix)),
    )
}

fn picked(to: Incarnation, f: Found) -> Result<Picked> {
    owned(to, (f.id, f.item, f.copy))
}

//! What the files beside a mail disk say of its restore (docs/managed-mailboxes-design.md §7).
//!
//! **The truth lies with the disk, not with the store** (P0-MBX-RESTORE): the store may be put back
//! from a backup of any time. So `restore-disk` writes into the disk's `.mbx` file, after whose it is,
//! a [`Mark`]: which image it puts there, and which restore that is.
//!
//! - **A marked disk boots for nobody but who carries out the steps after a restore**, and then only if the
//!   store's row holds that very restore ([`may_boot`]). So does one whose row alone knows of a restore. A
//!   server from before the mark takes the whole file for the plane's id, and refuses it too.
//! - **"Being placed" becomes "in place, steps outstanding" by the rename that places the image**, as the mark
//!   names it: there is no moment between the two.
//! - **A mark whose image isn't the one there boots nothing**: placing was cut short, and the disk there
//!   is the one from before, whose letters nobody sent yet. `restore-disk`, run again, finishes it.
//! - **[`Through`] outlasts the mark**, for as long as there is a disk of that plane: a store of the
//!   middle of the hold must be told that it is over, or it would cancel the letters written since.
//!
//! [`super::restored`] asks [`stands`] at each step, before any upgrade is undone and before a boot. At the
//! end of the hold, in this order, so that a kill in between is told by [`stands`]: [`say_through`],
//! `Store::mail_restore_through`, [`unmark`]. Each may be done again. So a row that says "through" of this
//! very restore is right, whatever the files say. A row is held and ended under the VM's lock: an undo of
//! an upgrade that already runs has it.

use super::places::{check, disk, marker, owner, owner_and_mark, read, write};
use super::upgrade::sync_parent;
use crate::offsite::restore_disk::mark::FileIs;
use crate::vm_identity::{VmRole, vm_id};
use anyhow::{Context, Result, bail, ensure};
use jkbase_common::vm_paths;
use jkbase_control::store::MailboxPlane;
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Why a disk that is in place doesn't boot, for the operator.
pub(crate) const STEPS_LEFT: &str = "the steps after that are outstanding: letters its copy still holds \
    may have been sent long ago, and are cancelled first. Until the server has done them its mail server \
    doesn't start, and nothing skips them";

/// Beside whose disk it is: this image is a copy that was put back, and isn't through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mark {
    /// The restore's name: `Restore::restored_at` in the plane's row.
    pub(crate) restored_at: u64,
    pub(crate) taken_unix: u64,
    /// The copy's record, by name.
    pub(crate) record: String,
    pub(crate) file: FileIs,
    /// The disk that is there until this one is could boot when it was marked. So if placing is cut short,
    /// it may be used on ([`give_up`]).
    #[serde(default)]
    pub(crate) fit_before: bool,
}

/// The last restore whose hold ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Through {
    mbx_id: String,
    pub(crate) restored_at: u64,
    pub(crate) taken_unix: u64,
    /// Empty if the disk had no mark any more.
    pub(crate) record: String,
    through_unix: u64,
}

/// How a plane's row stands to its disk, and what the keeper has to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stands {
    /// No restore is under way.
    No,
    /// Placing was cut short: boot nothing. [`may_boot`] says why.
    CutShort,
    /// The disk isn't through and the row doesn't know: `Store::hold_restored_mail` with these, first.
    HoldAgain { restored_at: u64, taken_unix: u64 },
    /// Row and disk agree, in place, steps outstanding: they are done from the first.
    Held,
    /// The disk is through and the row doesn't know, not even of the restore if it is from before that:
    /// `Store::hold_restored_mail` with these, `Store::mail_restore_through` at once, and [`unmark`]. No
    /// letter is cancelled. Before any reconcile: mailboxes deleted since are kept from then.
    EndRow { restored_at: u64, taken_unix: u64 },
    /// Both are through: only [`unmark`].
    Unmark,
}

fn through_path(data_dir: &Path, project: &str) -> PathBuf {
    let id = vm_id(project, VmRole::Mail);
    vm_paths::data_disks(data_dir, VmRole::Mail).join(format!("{id}.restored"))
}

/// What is on record of the last restore of `plane`'s disk that is through.
pub(crate) fn through(data_dir: &Path, plane: &MailboxPlane) -> Result<Option<Through>> {
    let path = through_path(data_dir, &plane.project_id);
    let Some(text) = read(&path)? else {
        return Ok(None);
    };
    let said: Through =
        serde_json::from_str(&text).with_context(|| format!("{} can't be read", path.display()))?;
    Ok(Some(said).filter(|t| t.mbx_id == plane.mbx_id))
}

fn said_through(data_dir: &Path, plane: &MailboxPlane, mark: &Mark) -> Result<bool> {
    Ok(through(data_dir, plane)?.is_some_and(|t| t.restored_at == mark.restored_at))
}

/// The mark on `plane`'s disk, if that isn't through.
pub(crate) fn unfinished(data_dir: &Path, plane: &MailboxPlane) -> Result<Option<Mark>> {
    let mark = match owner_and_mark(data_dir, &plane.project_id)? {
        Some((id, Some(mark))) if id == plane.mbx_id => mark,
        _ => return Ok(None),
    };
    let row = plane.restore.as_ref();
    let over = row.is_some_and(|r| r.restored_at == mark.restored_at && r.through_unix.is_some())
        || said_through(data_dir, plane, &mark)?;
    Ok((!over).then_some(mark))
}

/// Whether the image `mark` was written for has the disk's name.
pub(crate) fn is_placed(data_dir: &Path, project: &str, mark: &Mark) -> Result<bool> {
    let disk = disk(data_dir, project);
    match disk.symlink_metadata() {
        Ok(md) => Ok(md.is_file() && FileIs::of(&md).as_ref() == Some(&mark.file)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| disk.display().to_string()),
    }
}

/// `Err` if `plane`'s disk was put back and isn't through. `steps`: the restore whose steps the VM would
/// boot for, which is allowed ([`super::restored`]).
pub(super) fn may_boot(data_dir: &Path, plane: &MailboxPlane, steps: Option<u64>) -> Result<()> {
    let project = &plane.project_id;
    let mark = unfinished(data_dir, plane)?;
    if let Some(mark) = &mark {
        ensure!(
            is_placed(data_dir, project, mark)?,
            "a copy of the mail disk of {project} was being put back, and that was cut short: run \
             restore-disk again"
        );
        ensure!(
            holds(plane, mark.restored_at),
            "the mail disk of {project} was put back from a copy, and the store doesn't hold it"
        );
    }
    // The row alone is reason enough: the mark may be lost.
    let row = plane.restore.as_ref().filter(|_| plane.in_restore());
    ensure!(
        row.is_none_or(|r| steps == Some(r.restored_at)),
        "the mail disk of {project} was put back from a copy, and {STEPS_LEFT}"
    );
    Ok(())
}

fn holds(plane: &MailboxPlane, restored_at: u64) -> bool {
    let row = plane.restore.as_ref();
    plane.in_restore() && row.is_some_and(|r| r.restored_at == restored_at)
}

/// `plane` as the store has it now, against its disk.
pub(crate) fn stands(data_dir: &Path, plane: &MailboxPlane) -> Result<Stands> {
    if let Some(mark) = unfinished(data_dir, plane)? {
        return Ok(if !is_placed(data_dir, &plane.project_id, &mark)? {
            Stands::CutShort
        } else if holds(plane, mark.restored_at) {
            Stands::Held
        } else {
            Stands::HoldAgain {
                restored_at: mark.restored_at,
                taken_unix: mark.taken_unix,
            }
        });
    }
    let marked = owner_and_mark(data_dir, &plane.project_id)?
        .is_some_and(|(id, mark)| id == plane.mbx_id && mark.is_some());
    let row = plane.restore.as_ref();
    if let Some(t) = through(data_dir, plane)?
        // An earlier one's hold was over before a later one began.
        && row.is_none_or(|r| {
            r.restored_at < t.restored_at || (r.restored_at == t.restored_at && plane.in_restore())
        })
    {
        return Ok(Stands::EndRow {
            restored_at: t.restored_at,
            taken_unix: t.taken_unix,
        });
    }
    Ok(match (plane.in_restore(), marked) {
        (true, _) => Stands::Held,
        (false, true) => Stands::Unmark,
        (false, false) => Stands::No,
    })
}

/// Say for good that the restore `plane`'s row holds is through: from now on its disk is like any other.
pub(crate) fn say_through(data_dir: &Path, plane: &MailboxPlane, now: u64) -> Result<()> {
    let row = plane.restore.as_ref().context("no restore is on record")?;
    may_boot(data_dir, plane, Some(row.restored_at))?;
    let mark = match owner_and_mark(data_dir, &plane.project_id)? {
        Some((id, mark)) if id == plane.mbx_id => mark,
        other => bail!("the mail disk is of {:?}", other.map(|(id, _)| id)),
    };
    let said = Through {
        mbx_id: plane.mbx_id.clone(),
        restored_at: row.restored_at,
        taken_unix: row.taken_unix,
        record: mark.map(|m| m.record).unwrap_or_default(),
        through_unix: now,
    };
    let path = through_path(data_dir, &plane.project_id);
    write(&path, &serde_json::to_string(&said)?)
}

/// Take the mark of a restore that is through off `plane`'s disk.
pub(crate) fn unmark(data_dir: &Path, plane: &MailboxPlane, now: u64) -> Result<()> {
    ensure!(
        unfinished(data_dir, plane)?.is_none(),
        "the restore of the mail disk of {} isn't through",
        plane.project_id
    );
    match owner_and_mark(data_dir, &plane.project_id)? {
        Some((id, Some(mark))) if id == plane.mbx_id => {
            if !said_through(data_dir, plane, &mark)? {
                // Only the row said it.
                say_through(data_dir, plane, now)?;
            }
            write(&marker(data_dir, &plane.project_id), &plane.mbx_id)
        }
        _ => Ok(()),
    }
}

/// Whether the disk of `plane` that is there now is fit to boot if the restore about to be placed over it
/// is given up. One that is itself a restore's isn't, nor one whose mark can't be read.
pub(crate) fn fit_now(data_dir: &Path, plane: &MailboxPlane) -> bool {
    match unfinished(data_dir, plane) {
        // Cut short before: the disk is still the one that mark speaks of.
        Ok(Some(m)) => {
            m.fit_before && matches!(is_placed(data_dir, &plane.project_id, &m), Ok(false))
        }
        Ok(None) => check(data_dir, plane).is_ok() && disk(data_dir, &plane.project_id).is_file(),
        Err(_) => false,
    }
}

/// Take the mark off a disk that was never replaced: the restore was cut short, and is given up. For
/// `restore-disk`, with no server running, and after the row.
pub(crate) fn give_up(data_dir: &Path, plane: &MailboxPlane) -> Result<()> {
    ensure!(
        fit_now(data_dir, plane),
        "the mail disk of {} isn't one from before a restore",
        plane.project_id
    );
    write(&marker(data_dir, &plane.project_id), &plane.mbx_id)
}

/// Say for good that `plane`'s disk is, or is about to be, the image `mark` is about. For `restore-disk`,
/// with no server running.
pub(crate) fn put(data_dir: &Path, plane: &MailboxPlane, mark: &Mark) -> Result<()> {
    // A mark that can't be read is replaced: a new restore is the way out of it.
    let owner = owner(data_dir, &plane.project_id)?;
    ensure!(
        owner.as_ref().is_none_or(|id| *id == plane.mbx_id),
        "the mail disk is of {owner:?}"
    );
    let text = format!("{}\n{}", plane.mbx_id, serde_json::to_string(mark)?);
    write(&marker(data_dir, &plane.project_id), &text)
}

/// With the disk itself, before its marker.
pub(crate) fn remove(data_dir: &Path, project: &str) -> Result<()> {
    let path = through_path(data_dir, project);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
        Ok(()) => sync_parent(&path),
    }
}

#[cfg(test)]
#[path = "restore_mark_tests.rs"]
mod tests;

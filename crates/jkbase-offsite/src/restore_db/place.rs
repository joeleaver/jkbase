//! Fetching a copy and putting it in the local backup store, whole or not at all.
//!
//! **Order.** The row goes down `Pending`, then the file gets its name, then the row says
//! `Complete`: `jkbase db restore` takes only a complete one. The name is the copy's own
//! ([`backup_id`]), so a rerun finds what a run that was cut off left. What it finds counts only if
//! it is, byte for byte, the copy's; nothing is ever overwritten.
//!
//! **A row stays only with its file, and a file that is the copy always stays,** if need be with a
//! `Pending` row, which a rerun finishes: once the provider's copy has expired, it may be the only
//! one. The server's pruning keeps to that too ([`crate::db_retention`]).
//!
//! A copy holds a tenant's secrets: staging and store are readable only by us, and staging goes
//! at every start, error, Ctrl-C and end.

use super::super::restore::Opener;
use super::super::restore::cli::utc;
use super::super::restore::fetch::{fetch_main, open_copy, same};
use super::super::restore::install::{remove_tree, sync_dir};
use super::super::restore::interrupt::Interrupt;
use super::super::restore::pick::Picked;
use super::super::restore::room::{Free, Room};
use crate::db_backup_store::{BackupStore, private_dir};
use crate::db_backup_store::MAX_DB_BACKUP_BYTES;
use anyhow::{Context, Result, anyhow, ensure};
use jkbase_control::store::{BackupCopy, BackupStatus, DbBackup, PlacedBackup, Store};
use jkbase_s3::S3Client;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// In the backup store: no project id begins with a dot.
const STAGING: &str = ".restore";

/// Said when a second signal ends a run while it puts a backup in place.
const HALFWAY: &str = "Stopped halfway, as by a crash.\n\
    Next: run this again with the same copy, which finishes it. If you don't, delete \
    db-backups/.restore in the data directory: it may hold a tenant's database.";

/// The steps a crash can fall between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Fetched,
    /// The row is there, `Pending`.
    Noted,
    /// The file has its name.
    Linked,
    /// The row is `Complete`.
    Completed,
}

/// The machine to place backups on.
pub(super) struct Placer<'a> {
    pub(super) control: &'a Store,
    pub(super) backups: BackupStore,
    pub(super) s3: &'a S3Client,
    pub(super) opener: &'a Opener,
    pub(super) interrupt: &'a Interrupt,
    pub(super) now: u64,
    pub(super) disk: &'a dyn Fn(&Path) -> Result<Free>,
    /// Called after each step: tests crash there.
    #[cfg(test)]
    pub(super) after: &'a dyn Fn(Step) -> Result<()>,
}

/// A backup that is in the store now.
#[derive(Debug)]
pub(super) struct Placed {
    pub(super) row: DbBackup,
    /// It was there, whole, before this run.
    pub(super) already: bool,
}

/// Why one wasn't placed.
#[derive(Debug)]
pub(super) struct Failed {
    pub(super) cause: anyhow::Error,
    /// How things stand. Not part of the error: that may quote a copy or the provider, and must
    /// not pass for what the command itself says.
    pub(super) ending: String,
    /// It is in place all the same: only something after that failed.
    pub(super) placed: Option<DbBackup>,
}

/// The id the backup made of `copy` has here, the same at every try.
pub(super) fn backup_id(copy: &BackupCopy) -> String {
    let h: String = Sha256::digest(copy.record.name.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("bkp_{}_{h}", copy.taken_unix.saturating_mul(1000))
}

pub(super) fn staging(backups: &BackupStore) -> PathBuf {
    backups.root().join(STAGING)
}

/// Remove what a run left in staging, if anything.
pub(super) fn clear(backups: &BackupStore) -> Result<()> {
    let dir = staging(backups);
    remove_tree(&dir).with_context(|| {
        format!(
            "{} is left, and may hold a tenant's database: delete it",
            dir.display()
        )
    })
}

/// What placing one has done so far.
#[derive(Default)]
struct Done {
    /// This run wrote the row.
    noted: bool,
    /// What has the backup's name is this very copy.
    whole: bool,
    /// An earlier run left the file and an unfinished row; nothing says yet that they are good.
    left: bool,
    completed: Option<DbBackup>,
}

impl Placer<'_> {
    fn done(&self, _step: Step) -> Result<()> {
        #[cfg(test)]
        (self.after)(_step)?;
        Ok(())
    }

    /// Bring `picked` into the store. On an error, a row without its file goes, and a file that is
    /// the copy waits for a rerun.
    pub(super) async fn place(&self, picked: &Picked) -> Result<Placed, Failed> {
        let (pid, id) = (&picked.project.id, backup_id(&picked.copy));
        let mut done = Done::default();
        let placed = self.steps(picked, &id, &mut done).await;
        let mut problems = Vec::new();
        if placed.is_err()
            && done.noted
            && !done.whole
            && let Err(e) = self.control.delete_db_backup(pid, &id)
        {
            problems.push(format!("the unfinished backup {id} is still listed: {e:#}"));
        }
        if let Err(e) = clear(&self.backups) {
            problems.push(format!("{e:#}"));
        }
        let in_place = placed.as_ref().ok().map(|p| p.row.clone());
        let in_place = in_place.or(done.completed);
        let mut ending = if in_place.is_some() {
            format!(
                "Backup {id} of project {pid} is in place and whole. Its owner restores it with:\n  \
                 {}",
                restore_command(pid, &id)
            )
        } else if done.whole {
            unfinished(pid, &id)
        } else if done.left {
            left_over(pid, &id)
        } else if problems.is_empty() {
            not_placed(pid)
        } else {
            format!("No backup was placed for project {pid}.")
        };
        if !problems.is_empty() {
            ending += &format!(
                "\nNot put right by this run: {}.\n\
                 Next: run this again with the same copy, which puts it right.",
                problems.join("; ")
            );
        }
        self.interrupt.idle(ending.clone());
        let cause = match placed {
            Ok(p) if problems.is_empty() => return Ok(p),
            Ok(_) => anyhow!("not all could be cleaned up"),
            Err(e) => e,
        };
        Err(Failed {
            cause,
            ending,
            placed: in_place,
        })
    }

    async fn steps(&self, picked: &Picked, id: &str, done: &mut Done) -> Result<Placed> {
        let pid = picked.project.id.as_str();
        let file = &self.backups.committed_path(pid, id)?;
        let there = match file.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            m => m.map(|_| true)?,
        };
        let record = &picked.copy.record.name;
        let mut row = self.control.get_db_backup(pid, id)?;
        // Before anything can stop this run: a row without its file restores nothing.
        if !there
            && row
                .take_if(|r| r.off_host.as_ref().is_some_and(|o| &o.record == record))
                .is_some()
        {
            self.control.delete_db_backup(pid, id)?;
        }
        done.left = there && (row.as_ref()).is_some_and(|r| r.status != BackupStatus::Complete);
        let (main, _, _) = open_copy(self.control, self.s3, self.opener, picked).await?;
        ensure!(
            main.data_size <= MAX_DB_BACKUP_BYTES,
            "the copy is of {} bytes, and no database backup is larger than {MAX_DB_BACKUP_BYTES}",
            main.data_size
        );
        if there {
            let is_file = file.symlink_metadata()?.file_type().is_file();
            ensure!(
                is_file && same(file, &main).await? == Some(true),
                "{} is there and is not this copy: move it away",
                file.display()
            );
        }
        if let Some(row) = row.filter(|r| there && r.status == BackupStatus::Complete) {
            // It was just read whole: a mark of damage is out of date, and an older row lacks the sum.
            if !row.is_good() || row.is_unchecked() {
                let (size, sha) = (main.data_size, &main.data_sha256);
                self.control.complete_db_backup(pid, id, size, sha, "")?;
            }
            return Ok(Placed { row, already: true });
        }
        done.whole = there;

        private_dir(self.backups.root())?;
        let staging = staging(&self.backups);
        let staged = staging.join("backup.tar");
        if !there {
            self.interrupt.staging(&staging, not_placed(pid));
            private_dir(&staging)?;
            let room = Room::new(self.disk, self.backups.root())?;
            fetch_main(self.s3, &main, &staging, &staged, room, "backup").await?;
        }
        self.done(Step::Fetched)?;

        self.interrupt.placing(HALFWAY);
        let dir = self.backups.project_dir(pid)?;
        private_dir(&dir)?;
        let copy = &picked.copy;
        let mut row = self.control.place_db_backup(PlacedBackup {
            project_id: pid,
            generation: &picked.project.generation,
            backup_id: id,
            record,
            // A clock that was ahead: retention would keep it for as long.
            taken_unix: copy.taken_unix.min(self.now),
            size_bytes: main.data_size,
            summary: &format!(
                "off-host copy taken {}, placed by the operator",
                utc(copy.taken_unix)
            ),
        })?;
        done.noted = true;
        self.done(Step::Noted)?;
        if !there {
            // Not a rename, which would replace what came there meanwhile.
            std::fs::hard_link(&staged, file)
                .with_context(|| format!("putting the backup at {}", file.display()))?;
            done.whole = true;
        }
        self.done(Step::Linked)?;
        sync_dir(&dir)?;
        sync_dir(self.backups.root())?;
        row.status = BackupStatus::Complete;
        self.control
            .complete_db_backup(pid, id, main.data_size, &main.data_sha256, "")?;
        done.completed = Some(row.clone());
        self.done(Step::Completed)?;
        Ok(Placed {
            row,
            already: false,
        })
    }
}

/// How things stand for `project` when nothing was placed.
pub(super) fn not_placed(project: &str) -> String {
    format!(
        "No backup was placed for project {project}, and none that was here is changed.\n\
         Next: run this again, once what stopped it is put right."
    )
}

/// How things stand when the file is there and its row doesn't say `Complete`.
pub(super) fn unfinished(project: &str, id: &str) -> String {
    format!(
        "Backup {id} of project {project} is here, whole, but not finished: it can't be restored \
         yet.\n\
         Next: run this again with the same copy, which finishes it."
    )
}

/// How things stand when an earlier run left it like that, and this one failed before it could
/// tell whether the file is the copy.
pub(super) fn left_over(project: &str, id: &str) -> String {
    format!(
        "Backup {id} of project {project} is here from an earlier run, but not finished: it can't \
         be restored yet. This run changed nothing.\n\
         Next: run this again with the same copy, once what stopped it is put right."
    )
}

/// What the owner of `project` runs to restore its backup `id`.
pub(super) fn restore_command(project: &str, id: &str) -> String {
    format!("jkbase db restore {id} --project {project}")
}

/// Remove the placed backup `id` of `project`, file first: a row without one restores nothing, but
/// a file without a row is a tenant's database nobody knows of.
pub(super) async fn discard(
    control: &Store,
    backups: &BackupStore,
    project: &str,
    id: &str,
) -> Result<()> {
    let row = control
        .get_db_backup(project, id)?
        .with_context(|| format!("project {project} has no backup {id:?}"))?;
    ensure!(
        row.off_host.is_some(),
        "backup {id} was taken on this machine, not placed by restore-db"
    );
    backups.delete(project, id).await?;
    sync_dir(&backups.project_dir(project)?).or_else(|e| {
        // Its directory may be as gone as the file.
        let gone = !backups.project_dir(project)?.exists();
        if gone { Ok(()) } else { Err(e) }
    })?;
    control.delete_db_backup(project, id)?;
    Ok(())
}

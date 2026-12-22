//! Fetching a copy and putting it in the local backup store, whole or not at all.
//!
//! **Order.** The row goes down `Pending`, then the file gets its name, then the row says
//! `Complete`: `jkbase db restore` takes only a complete one. The name is the copy's own
//! ([`backup_id`]), so a rerun finds what a run that was cut off left. What it finds counts only if
//! it is, byte for byte, the copy's; nothing is ever overwritten.
//!
//! A copy holds a tenant's secrets: staging and store are readable only by us, and staging goes
//! at every start, error, Ctrl-C and end.

use super::super::restore::Opener;
use super::super::restore::cli::utc;
use super::super::restore::fetch::{fetch_main, open_copy, same};
use super::super::restore::install::{remove_file, remove_tree, sync_dir};
use super::super::restore::interrupt::Interrupt;
use super::super::restore::pick::Picked;
use super::super::restore::room::{Free, Room};
use crate::db_backup_store::{BackupStore, private_dir};
use crate::db_ops::MAX_DB_BACKUP_BYTES;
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
    noted: bool,
    /// The file this run gave its name.
    linked: Option<PathBuf>,
    completed: bool,
}

impl Placer<'_> {
    fn done(&self, _step: Step) -> Result<()> {
        #[cfg(test)]
        (self.after)(_step)?;
        Ok(())
    }

    /// Bring `picked` into the store. On an error, what this run did is taken back.
    pub(super) async fn place(&self, picked: &Picked) -> Result<Placed, Failed> {
        let (pid, id) = (&picked.project.id, backup_id(&picked.copy));
        let mut done = Done::default();
        let placed = self.steps(picked, &id, &mut done).await;
        let mut problems = Vec::new();
        if placed.is_err() && !done.completed {
            if let Some(file) = &done.linked
                && let Err(e) = remove_file(file)
            {
                problems.push(format!("{} is left: {e:#}", file.display()));
            }
            if done.noted
                && let Err(e) = self.control.delete_db_backup(pid, &id)
            {
                problems.push(format!("the unfinished backup {id} is still listed: {e:#}"));
            }
        }
        if let Err(e) = clear(&self.backups) {
            problems.push(format!("{e:#}"));
        }
        let in_place = placed.is_ok() || done.completed;
        let mut ending = match (in_place, problems.is_empty()) {
            (true, _) => format!("Backup {id} of project {pid} is in place and whole."),
            (false, true) => not_placed(pid),
            (false, false) => format!("No backup was placed for project {pid}."),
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
        Err(Failed { cause, ending })
    }

    async fn steps(&self, picked: &Picked, id: &str, done: &mut Done) -> Result<Placed> {
        let pid = picked.project.id.as_str();
        let file = &self.backups.committed_path(pid, id)?;
        let (main, _, _) = open_copy(self.control, self.s3, self.opener, picked).await?;
        ensure!(
            main.data_size <= MAX_DB_BACKUP_BYTES,
            "the copy is of {} bytes, and no database backup is larger than {MAX_DB_BACKUP_BYTES}",
            main.data_size
        );
        let there = match file.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            m => {
                let whole = m?.file_type().is_file() && same(file, &main).await? == Some(true);
                ensure!(
                    whole,
                    "{} is there and is not this copy: move it away",
                    file.display()
                );
                true
            }
        };
        let row = self.control.get_db_backup(pid, id)?;
        if let Some(row) = row.filter(|r| there && r.status == BackupStatus::Complete) {
            return Ok(Placed { row, already: true });
        }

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
            record: &copy.record.name,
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
            done.linked = Some(file.clone());
        }
        self.done(Step::Linked)?;
        sync_dir(&dir)?;
        sync_dir(self.backups.root())?;
        row.status = BackupStatus::Complete;
        self.control
            .set_db_backup_status(pid, id, row.status, row.size_bytes, "")?;
        done.completed = true;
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
        "No backup was placed for project {project}, and what was here is unchanged.\n\
         Next: run this again, once what stopped it is put right."
    )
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

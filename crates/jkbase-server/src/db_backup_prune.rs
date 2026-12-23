//! Deleting the managed-DB backups that [`to_prune`] says are past their bound, after every backup.
//!
//! **Nothing is deleted on the strength of a mark alone.** A mark of damage may be out of date, and
//! deleting is for good. So a damaged backup is looked at again right before, bytes included:
//! - found good, its mark goes, and it is kept or not as any good one;
//! - found damaged, it goes;
//! - if that can't be told (it can't be read, or all of its project's files are away), it stays, as
//!   does one whose file can't be deleted. A disk that fails like that isn't filled up for it: at
//!   [`Store::MAX_DB_BACKUPS_PER_PROJECT`] no new backup is made, which the log says, until the
//!   disk is well or the project's files are put right.

use crate::db_backup_check::{Found, Look, look, record};
use crate::db_backup_store::BackupStore;
use crate::db_ops::now_ms;
use crate::db_retention::to_prune;
use jkbase_control::store::{DbBackup, Store};
use std::collections::HashMap;
use tracing::warn;

/// How many files one run reads whole: it holds one of the host's few permits for backups. At most
/// one more is damaged with each backup, so none is left over for long.
const READS: usize = 1;

/// Bound `project_id`'s backups. Run after every attempt, so a run of failures can't reach the cap
/// and end backups.
pub(crate) async fn prune(store: &Store, files: &BackupStore, project_id: &str) {
    let has_file = |b: &DbBackup| files.has_file(project_id, &b.backup_id);
    // Of the damaged ones looked at: whether they still are.
    let mut damaged = HashMap::new();
    let mut reads = READS;
    let past = loop {
        let backups = match store.list_db_backups(project_id) {
            Ok(b) => b,
            Err(e) => {
                warn!(project = %project_id, error = %e, "old db backups are not deleted: they can't be listed");
                return;
            }
        };
        let past = to_prune(backups, now_ms(), has_file);
        // The oldest first. Each once, so this ends.
        let next = (past.iter()).rfind(|b| b.is_damaged() && !damaged.contains_key(&b.backup_id));
        let Some(b) = next else { break past };
        // One found good changes which others are past their bound.
        let still = still_damaged(store, files, b, &mut reads).await;
        damaged.insert(b.backup_id.clone(), still);
    };
    for b in past {
        let id = &b.backup_id;
        if b.is_damaged() && damaged.get(id) != Some(&true) {
            continue;
        }
        // The file first: one without a row is a tenant's database nobody knows of.
        if let Err(e) = files.delete(project_id, id).await {
            warn!(project = %project_id, backup = %id, error = %format!("{e:#}"), "an old db backup can't be deleted; it stays listed");
            continue;
        }
        if let Err(e) = store.delete_db_backup(project_id, id) {
            warn!(project = %project_id, backup = %id, error = %e, "a deleted db backup is still listed");
        }
    }
}

/// Whether the file of `backup`, which is marked, is known now not to be what was stored. If it is
/// good, the mark goes.
async fn still_damaged(
    store: &Store,
    files: &BackupStore,
    backup: &DbBackup,
    reads: &mut usize,
) -> bool {
    let at = now_ms();
    let mut found = look(files, backup, Look::Length).await;
    if matches!(found, Ok(Found::Sound(_))) && backup.sha256.is_some() {
        if *reads == 0 {
            return false;
        }
        found = look(files, backup, Look::Bytes).await;
        // One that can't be read doesn't keep the next from being looked at.
        *reads -= usize::from(found.is_ok());
    }
    let why = match found {
        Ok(Found::Sound(_)) => {
            record(store, backup, at, None);
            return false;
        }
        Ok(Found::Damaged(_)) => return true,
        Ok(Found::Away(why)) => why,
        Err(e) => format!("{e:#}"),
    };
    warn!(project = %backup.project_id, backup = %backup.backup_id, why, "a damaged db backup past its time is kept: whether it still is damaged can't be told");
    false
}

#[cfg(test)]
mod tests;

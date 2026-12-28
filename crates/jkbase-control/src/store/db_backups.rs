//! The managed-DB backup catalog ([RB6]/[RB8]).

use super::*;
use jkbase_backup::ItemKind;

/// Lifecycle of a managed-DB backup ([RB8]). A backup is a two-phase operation: the row is
/// written `Pending`, the tar is pulled + stored + its end-of-archive marker validated, and
/// only then is the row flipped to `Complete`. A truncated/failed stream lands `Failed`
/// (its partial object deleted). Restore refuses any non-`Complete` backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackupStatus {
    Pending,
    Complete,
    Failed,
}

/// One catalog entry for a managed-DB backup. Metadata only — the tar itself lives in the
/// platform object store at [`Self::object_key`], NEVER in redb. The `object_key` is
/// server-authored (derived from `project_id` + `backup_id`); restore resolves an opaque
/// `backup_id` through the per-project index to this key, so a caller can never point restore
/// at an arbitrary storage path ([RB6]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbBackup {
    pub backup_id: String,
    pub project_id: String,
    /// The tenant that owned the project when the backup was taken; re-checked against the
    /// project's current owner on restore (an orphaned backup can't be inherited). Empty on
    /// an older record → fails the re-bind → safe.
    #[serde(default)]
    pub tenant_id: String,
    pub created_at_ms: u64,
    /// Size of the stored tar, filled in when the backup completes (0 while `Pending`).
    #[serde(default)]
    pub size_bytes: u64,
    /// Key in the platform `db-backups` object store (server-authored, not caller-supplied).
    pub object_key: String,
    /// Short human summary from the tar `MANIFEST.json` (e.g. sst count / max_version); best
    /// effort, empty until complete.
    #[serde(default)]
    pub manifest_summary: String,
    pub status: BackupStatus,
    /// Set on one that `restore-db` placed from an off-host copy, `None` on every backup taken here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_host: Option<OffHostCopy>,
    /// Of the tar as it was stored, hex. `None` on a row from before it was kept: such a backup is
    /// unchecked, and restored as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// When the file was last held against `sha256`; storing it counts. `None`: that is due, as it
    /// is as soon as a file that was gone or of another length is as long as it should be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at_ms: Option<u64>,
    /// Since when the file is known not to be what was stored, or gone. Beside `status`, whose
    /// values an older server must be able to read. A later check that finds the file good clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub damaged_at_ms: Option<u64>,
}

/// Where a placed backup came from, and whether it has served its purpose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffHostCopy {
    /// The name of the copy's record.
    pub record: String,
    /// When it was last restored into the project's database; `None`: not yet.
    #[serde(default)]
    pub restored_at_ms: Option<u64>,
}

impl DbBackup {
    /// Whole, and not known to be damaged since: what counts as a good backup, and may be restored.
    pub fn is_good(&self) -> bool {
        self.status == BackupStatus::Complete && self.damaged_at_ms.is_none()
    }

    pub fn is_damaged(&self) -> bool {
        self.status == BackupStatus::Complete && self.damaged_at_ms.is_some()
    }

    /// Whole when it was stored, but nothing on record tells whether it still is.
    pub fn is_unchecked(&self) -> bool {
        self.status == BackupStatus::Complete && self.sha256.is_none()
    }

    /// Placed from off-host and not restored yet: it may be all that is left of a lost database,
    /// so nothing prunes it and no limit counts it.
    pub fn is_waiting(&self) -> bool {
        (self.off_host.as_ref()).is_some_and(|o| o.restored_at_ms.is_none())
    }

    /// What retention goes by: a placed backup's data is old, but it was wanted only now.
    pub fn retained_from_ms(&self) -> u64 {
        let restored = self.off_host.as_ref().and_then(|o| o.restored_at_ms);
        self.created_at_ms.max(restored.unwrap_or(0))
    }
}

/// What a look at a backup's file found of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFound {
    /// What was stored.
    Good,
    /// Of the right length, but read whole, and other bytes.
    OtherBytes,
    /// Gone, or of another length: its bytes weren't read.
    GoneOrResized,
}

/// A backup to be placed: what [`Store::place_db_backup`] records.
#[derive(Debug, Clone, Copy)]
pub struct PlacedBackup<'a> {
    pub project_id: &'a str,
    /// The generation it was picked for (P0-CAT-1).
    pub generation: &'a str,
    pub backup_id: &'a str,
    /// The copy's record.
    pub record: &'a str,
    pub taken_unix: u64,
    pub size_bytes: u64,
    pub summary: &'a str,
}

fn object_key(project_id: &str, backup_id: &str) -> String {
    format!("{project_id}/{backup_id}.tar")
}

/// How many of `project_id`'s backups count towards the cap.
fn counted(txn: &redb::WriteTransaction, project_id: &str) -> Result<usize> {
    let index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
    let primary = txn.open_table(DB_BACKUPS)?;
    let (lo, hi) = (format!("{project_id}:"), format!("{project_id};"));
    let mut n = 0;
    for entry in index.range(lo.as_str()..hi.as_str())? {
        let (_, id) = entry?;
        let row = primary.get(std::str::from_utf8(id.value())?)?;
        let waiting = match row {
            Some(v) => serde_json::from_slice::<DbBackup>(v.value())?.is_waiting(),
            None => false,
        };
        n += usize::from(!waiting);
    }
    Ok(n)
}

impl Store {
    // -- Managed-DB backup catalog ([RB6]/[RB8]) --

    /// Hard cap on retained backups per project (retention bound); past it all new ones are refused
    /// (mirrors [`Self::MAX_DB_ACCESS_KEYS_PER_PROJECT`]). Pruning keeps below it, but for damaged
    /// ones it can't look at again, or can't delete: it bounds what a failing disk makes us keep.
    /// Backups that wait for their restore ([`DbBackup::is_waiting`]) don't count.
    pub const MAX_DB_BACKUPS_PER_PROJECT: usize = 45;

    /// Record a new `Pending` backup row (primary + per-project index in one txn). The caller
    /// (backup executor) then streams the tar and flips status via [`Self::complete_db_backup`].
    /// Errs at the per-project cap or on an id collision.
    pub fn create_db_backup(
        &self,
        project_id: &str,
        tenant_id: &str,
        backup_id: &str,
        object_key: &str,
    ) -> Result<DbBackup> {
        let rec = DbBackup {
            backup_id: backup_id.to_string(),
            project_id: project_id.to_string(),
            tenant_id: tenant_id.to_string(),
            created_at_ms: auth::timestamp_ms(),
            size_bytes: 0,
            object_key: object_key.to_string(),
            manifest_summary: String::new(),
            status: BackupStatus::Pending,
            off_host: None,
            sha256: None,
            checked_at_ms: None,
            damaged_at_ms: None,
        };
        let index_key = format!("{project_id}:{backup_id}");
        let txn = self.db.begin_write()?;
        {
            if counted(&txn, project_id)? >= Self::MAX_DB_BACKUPS_PER_PROJECT {
                return Err(anyhow::anyhow!(
                    "backup limit reached ({} per project): older ones could not be removed; ask \
                     the operator of this server",
                    Self::MAX_DB_BACKUPS_PER_PROJECT
                ));
            }
            let mut index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
            let mut primary = txn.open_table(DB_BACKUPS)?;
            if primary.get(backup_id)?.is_some() {
                return Err(anyhow::anyhow!("backup id collision; retry"));
            }
            let data = serde_json::to_vec(&rec)?;
            primary.insert(backup_id, data.as_slice())?;
            index.insert(index_key.as_str(), backup_id.as_bytes())?;
        }
        txn.commit()?;
        Ok(rec)
    }

    /// A backup is considered "in progress" while a `Pending` row younger than this exists —
    /// used for single-flight (one backup per project at a time). A `Pending` row older than
    /// this is treated as stale (the server crashed mid-backup) and no longer blocks a new one.
    pub const BACKUP_STALE_MS: u64 = 30 * 60 * 1000;

    /// True if the project has a non-stale `Pending` backup (single-flight guard). Prevents a
    /// tenant from accumulating 30 concurrent Pending rows and a project from re-firing a backup
    /// while one is running.
    pub fn has_active_backup(&self, project_id: &str) -> Result<bool> {
        let now = auth::timestamp_ms();
        Ok(self.list_db_backups(project_id)?.iter().any(|b| {
            b.status == BackupStatus::Pending
                && b.off_host.is_none()
                && now.saturating_sub(b.created_at_ms) < Self::BACKUP_STALE_MS
        }))
    }

    /// Create a `Pending` backup row with a server-authored id + object key ([RB6]). The single
    /// place both the on-demand endpoint and the nightly loop mint a backup, so the object key
    /// is never caller-influenced.
    pub fn create_db_backup_auto(&self, project_id: &str, tenant_id: &str) -> Result<DbBackup> {
        let backup_id = auth::generate_backup_id();
        let object_key = object_key(project_id, &backup_id);
        self.create_db_backup(project_id, tenant_id, &backup_id, &object_key)
    }

    /// Record a backup that `restore-db` is about to put in the local store: `Pending` until
    /// [`Self::complete_db_backup`], owned by the project's present owner. One already recorded
    /// from the same copy starts over, waiting again. Refuses unless the project is registered
    /// under `b.generation`, in the same transaction (P0-CAT-1).
    pub fn place_db_backup(&self, b: PlacedBackup<'_>) -> Result<DbBackup> {
        let pid = b.project_id;
        let txn = self.db.begin_write()?;
        let project = match txn.open_table(PROJECTS)?.get(pid)? {
            Some(v) => serde_json::from_slice::<Project>(v.value())?,
            None => anyhow::bail!("no project {pid}"),
        };
        anyhow::ensure!(
            project.generation.as_deref() == Some(b.generation),
            "project {pid} was re-registered since its copy was picked"
        );
        let rec = DbBackup {
            backup_id: b.backup_id.to_string(),
            project_id: pid.to_string(),
            tenant_id: project.tenant_id.unwrap_or_default(),
            created_at_ms: b.taken_unix.saturating_mul(1000),
            size_bytes: b.size_bytes,
            object_key: object_key(pid, b.backup_id),
            manifest_summary: b.summary.to_string(),
            status: BackupStatus::Pending,
            off_host: Some(OffHostCopy {
                record: b.record.to_string(),
                restored_at_ms: None,
            }),
            sha256: None,
            checked_at_ms: None,
            damaged_at_ms: None,
        };
        {
            let mut primary = txn.open_table(DB_BACKUPS)?;
            if let Some(v) = primary.get(b.backup_id)? {
                let was: DbBackup = serde_json::from_slice(v.value())?;
                anyhow::ensure!(
                    was.project_id == pid
                        && was.off_host.as_ref().is_some_and(|o| o.record == b.record),
                    "backup id {} is another backup's",
                    b.backup_id
                );
            }
            primary.insert(b.backup_id, serde_json::to_vec(&rec)?.as_slice())?;
            txn.open_table(DB_BACKUPS_BY_PROJECT)?.insert(
                format!("{pid}:{}", b.backup_id).as_str(),
                b.backup_id.as_bytes(),
            )?;
        }
        txn.commit()?;
        Ok(rec)
    }

    /// The project's database was restored from this backup. A placed one has then served its
    /// purpose, and ordinary retention applies, from now on; for any other this is a no-op.
    pub fn record_db_restored(&self, project_id: &str, backup_id: &str) -> Result<()> {
        self.update_db_backup(project_id, backup_id, |rec| {
            let Some(from) = &mut rec.off_host else {
                return false;
            };
            from.restored_at_ms = Some(auth::timestamp_ms());
            true
        })?;
        Ok(())
    }

    /// Whether the catalogue has an off-host copy of the very bytes `backup` was stored with, of
    /// the project as it is now (P0-CAT-1), not known to be bad. Rows that can't be read are passed over: this
    /// only words what an owner is told.
    pub fn has_off_host_copy(&self, backup: &DbBackup) -> Result<bool> {
        let (Some(sha), Some(generation)) =
            (&backup.sha256, self.project_generation(&backup.project_id)?)
        else {
            return Ok(false);
        };
        let now = auth::timestamp_ms() / 1000;
        let all = catalogue_read::items_in(&self.db.begin_read()?, &backup.project_id)?;
        for (id, item) in all.read {
            if item.kind != ItemKind::Database || item.project_generation != generation {
                continue;
            }
            // One that can't be read may be the other's place to be found in.
            let copies = self.list_backup_copies(&id).unwrap_or_default();
            if copies.iter().any(|c| {
                c.main.as_ref().is_some_and(|m| m.data_sha256 == *sha)
                    && c.is_kept(now)
                    && c.verdict.is_none_or(|v| v.good)
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Why the damaged `backup` can't be restored, and what can be done, for its owner.
    pub fn damaged_backup_told(&self, backup: &DbBackup) -> String {
        let elsewhere = match self.has_off_host_copy(backup) {
            Ok(true) => {
                ". An off-server copy of this one exists: the operator of this server can bring \
                 it back"
            }
            _ => "",
        };
        format!(
            "backup '{}' is damaged: its file on this server is gone, or no longer what was \
             stored. Restore another one{elsewhere}",
            backup.backup_id
        )
    }

    /// Resolve a backup by (`project_id`, `backup_id`) via the per-project index key, so a
    /// tenant can't resolve another project's backup by guessing the id ([RB6]). `None` if
    /// unknown for this project.
    pub fn get_db_backup(&self, project_id: &str, backup_id: &str) -> Result<Option<DbBackup>> {
        let index_key = format!("{project_id}:{backup_id}");
        let txn = self.db.begin_read()?;
        let index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
        if index.get(index_key.as_str())?.is_none() {
            return Ok(None);
        }
        let primary = txn.open_table(DB_BACKUPS)?;
        match primary.get(backup_id)? {
            Some(v) => Ok(Some(serde_json::from_slice(v.value())?)),
            None => Ok(None),
        }
    }

    /// List a project's backups (newest first). Bounded range scan over the index.
    pub fn list_db_backups(&self, project_id: &str) -> Result<Vec<DbBackup>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
        let primary = txn.open_table(DB_BACKUPS)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for entry in index.range(lo.as_str()..hi.as_str())? {
            let (_k, v) = entry?;
            let id = String::from_utf8_lossy(v.value()).into_owned();
            if let Some(rec) = primary.get(id.as_str())? {
                out.push(serde_json::from_slice::<DbBackup>(rec.value())?);
            }
        }
        out.sort_by_key(|b| std::cmp::Reverse(b.created_at_ms));
        Ok(out)
    }

    /// The (project, id) of every backup on record, a project's together and newest first. No row is
    /// read, so one that can't be hides no other.
    pub fn db_backup_ids(&self) -> Result<Vec<(String, String)>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
        let mut ids = Vec::new();
        for entry in index.iter()?.rev() {
            let (key, _) = entry?;
            if let Some((project, id)) = key.value().split_once(':') {
                ids.push((project.to_string(), id.to_string()));
            }
        }
        Ok(ids)
    }

    /// Update a backup's status (+ size/summary on completion). Scoped to `project_id` via the
    /// index so a stray call can't mutate another project's row. No-op if the row is gone.
    pub fn set_db_backup_status(
        &self,
        project_id: &str,
        backup_id: &str,
        status: BackupStatus,
        size_bytes: u64,
        manifest_summary: &str,
    ) -> Result<()> {
        self.update_db_backup(project_id, backup_id, |rec| {
            rec.status = status;
            if size_bytes > 0 {
                rec.size_bytes = size_bytes;
            }
            if !manifest_summary.is_empty() {
                rec.manifest_summary = manifest_summary.to_string();
            }
            true
        })?;
        Ok(())
    }

    /// The backup is stored whole: `size_bytes` whose SHA-256 is `sha256`, hex. Any mark of damage
    /// goes. As [`Self::set_db_backup_status`] otherwise.
    pub fn complete_db_backup(
        &self,
        project_id: &str,
        backup_id: &str,
        size_bytes: u64,
        sha256: &str,
        manifest_summary: &str,
    ) -> Result<()> {
        self.update_db_backup(project_id, backup_id, |rec| {
            rec.status = BackupStatus::Complete;
            rec.size_bytes = size_bytes;
            rec.sha256 = Some(sha256.to_string());
            rec.checked_at_ms = Some(auth::timestamp_ms());
            rec.damaged_at_ms = None;
            if !manifest_summary.is_empty() {
                rec.manifest_summary = manifest_summary.to_string();
            }
            true
        })?;
        Ok(())
    }

    /// Record what a look at `seen`'s file, begun at `at_ms`, found. Only if the row still says of
    /// the file what `seen` does; whether that changed it.
    pub fn record_db_backup_check(
        &self,
        seen: &DbBackup,
        at_ms: u64,
        found: FileFound,
    ) -> Result<bool> {
        self.update_db_backup(&seen.project_id, &seen.backup_id, |rec| {
            if rec.status != BackupStatus::Complete
                || (rec.size_bytes, &rec.sha256) != (seen.size_bytes, &seen.sha256)
            {
                return false;
            }
            let was = (rec.damaged_at_ms, rec.checked_at_ms);
            let read = found != FileFound::GoneOrResized && rec.sha256.is_some();
            rec.damaged_at_ms =
                (found != FileFound::Good).then(|| rec.damaged_at_ms.unwrap_or(at_ms));
            rec.checked_at_ms = read.then_some(at_ms);
            was != (rec.damaged_at_ms, rec.checked_at_ms)
        })
    }

    /// Make `backup_id`'s row one that can't be read.
    #[cfg(any(test, feature = "test-support"))]
    pub fn break_db_backup_row(&self, backup_id: &str) {
        let txn = self.db.begin_write().unwrap();
        (txn.open_table(DB_BACKUPS).unwrap())
            .insert(backup_id, &b"{"[..])
            .unwrap();
        txn.commit().unwrap();
    }

    /// Make the next check of the backup's file due now.
    pub fn recheck_db_backup(&self, project_id: &str, backup_id: &str) -> Result<()> {
        self.update_db_backup(project_id, backup_id, |rec| {
            rec.checked_at_ms.take().is_some()
        })?;
        Ok(())
    }

    /// Change the row, unless `change` says there is nothing to. Scoped to `project_id` via the
    /// index; whether it was written.
    fn update_db_backup(
        &self,
        project_id: &str,
        backup_id: &str,
        change: impl FnOnce(&mut DbBackup) -> bool,
    ) -> Result<bool> {
        let index_key = format!("{project_id}:{backup_id}");
        let txn = self.db.begin_write()?;
        let changed = {
            let index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
            let owned = index.get(index_key.as_str())?.is_some();
            let mut primary = txn.open_table(DB_BACKUPS)?;
            let row = primary
                .get(backup_id)?
                .map(|v| serde_json::from_slice::<DbBackup>(v.value()))
                .transpose()?;
            let mut row = row.filter(|_| owned);
            let changed = row.as_mut().is_some_and(change);
            if let (true, Some(row)) = (changed, &row) {
                primary.insert(backup_id, serde_json::to_vec(row)?.as_slice())?;
            }
            changed
        };
        if changed {
            txn.commit()?;
        } else {
            txn.abort()?;
        }
        Ok(changed)
    }

    /// Delete one backup row (both tables), scoped to `project_id`. Returns the deleted row so
    /// the caller can GC the blob. NB: the blob deletion is the caller's job ([RB11]).
    pub fn delete_db_backup(&self, project_id: &str, backup_id: &str) -> Result<Option<DbBackup>> {
        let index_key = format!("{project_id}:{backup_id}");
        let txn = self.db.begin_write()?;
        let removed = {
            let mut index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
            if index.remove(index_key.as_str())?.is_none() {
                None
            } else {
                let mut primary = txn.open_table(DB_BACKUPS)?;
                let rec = primary
                    .get(backup_id)?
                    .map(|v| serde_json::from_slice::<DbBackup>(v.value()))
                    .transpose()?;
                primary.remove(backup_id)?;
                rec
            }
        };
        txn.commit()?;
        Ok(removed)
    }

    /// Delete ALL of a project's backup rows (teardown), returning them so the caller GCs the
    /// blobs. Collect-then-delete (redb forbids mutating a table mid-iteration).
    pub fn delete_all_db_backups(&self, project_id: &str) -> Result<Vec<DbBackup>> {
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let txn = self.db.begin_write()?;
        let mut removed = Vec::new();
        {
            let mut index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
            let entries: Vec<(String, String)> = index
                .range(lo.as_str()..hi.as_str())?
                .filter_map(|e| e.ok())
                .map(|(k, v)| {
                    (
                        k.value().to_string(),
                        String::from_utf8_lossy(v.value()).into_owned(),
                    )
                })
                .collect();
            let mut primary = txn.open_table(DB_BACKUPS)?;
            for (index_key, id) in entries {
                index.remove(index_key.as_str())?;
                if let Some(v) = primary.get(id.as_str())?
                    && let Ok(rec) = serde_json::from_slice::<DbBackup>(v.value())
                {
                    removed.push(rec);
                }
                primary.remove(id.as_str())?;
            }
        }
        txn.commit()?;
        Ok(removed)
    }
}

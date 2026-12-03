//! The managed-DB backup catalog ([RB6]/[RB8]).

use super::*;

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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

impl Store {
    // -- Managed-DB backup catalog ([RB6]/[RB8]) --

    /// Hard cap on retained backups per project (retention bound). The nightly loop prunes to
    /// this; on-demand backups past it are refused (mirrors [`Self::MAX_DB_ACCESS_KEYS_PER_PROJECT`]).
    pub const MAX_DB_BACKUPS_PER_PROJECT: usize = 30;

    /// Record a new `Pending` backup row (primary + per-project index in one txn). The caller
    /// (backup executor) then streams the tar and flips status via [`Self::set_db_backup_status`].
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
        };
        let index_key = format!("{project_id}:{backup_id}");
        let txn = self.db.begin_write()?;
        {
            let lo = format!("{project_id}:");
            let hi = format!("{project_id};");
            let mut index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
            if index.range(lo.as_str()..hi.as_str())?.count() >= Self::MAX_DB_BACKUPS_PER_PROJECT {
                return Err(anyhow::anyhow!(
                    "backup limit reached ({} per project); prune older backups first",
                    Self::MAX_DB_BACKUPS_PER_PROJECT
                ));
            }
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
                && now.saturating_sub(b.created_at_ms) < Self::BACKUP_STALE_MS
        }))
    }

    /// Create a `Pending` backup row with a server-authored id + object key ([RB6]). The single
    /// place both the on-demand endpoint and the nightly loop mint a backup, so the object key
    /// is never caller-influenced.
    pub fn create_db_backup_auto(&self, project_id: &str, tenant_id: &str) -> Result<DbBackup> {
        let backup_id = auth::generate_backup_id();
        let object_key = format!("{project_id}/{backup_id}.tar");
        self.create_db_backup(project_id, tenant_id, &backup_id, &object_key)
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
        let index_key = format!("{project_id}:{backup_id}");
        let txn = self.db.begin_write()?;
        {
            let owned = {
                let index = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
                index.get(index_key.as_str())?.is_some()
            };
            if owned {
                let mut primary = txn.open_table(DB_BACKUPS)?;
                let existing = primary
                    .get(backup_id)?
                    .map(|v| serde_json::from_slice::<DbBackup>(v.value()))
                    .transpose()?;
                if let Some(mut rec) = existing {
                    rec.status = status;
                    if size_bytes > 0 {
                        rec.size_bytes = size_bytes;
                    }
                    if !manifest_summary.is_empty() {
                        rec.manifest_summary = manifest_summary.to_string();
                    }
                    let data = serde_json::to_vec(&rec)?;
                    primary.insert(backup_id, data.as_slice())?;
                }
            }
        }
        txn.commit()?;
        Ok(())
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

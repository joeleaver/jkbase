//! Platform-owned managed-DB backup blob store ([RB4]).
//!
//! A plain per-project filesystem layout under `{data_dir}/db-backups/{project_id}/{backup_id}.tar`.
//! This is deliberately NOT a tenant `ObjectStore`: it is never wired into any HTTP router
//! (no SigV4/console/proxy surface), it is off tenant quota by construction (never summed by
//! `project_storage_bytes`), and a tenant can neither address nor delete a snapshot through the
//! object-store path. The host stores/serves the tar as OPAQUE bytes — it never mounts or parses
//! a guest filesystem (the tar came from the guest, but is only ever written whole and read whole,
//! then handed back to the SAME guest to untar).
//!
//! A tar holds a tenant's whole database, secrets included: files are 0600 and directories 0700.
//! Ones from before that was the rule may still be wider: the root, made 0700 at every boot
//! ([`BackupStore::lock_down`]), keeps everybody else out of them.
//!
//! Per-project layout makes teardown GC a single `remove_dir_all` ([RB11]); the hex-keyed
//! `ObjectStore` layout would defeat that.

use crate::db_backup_tar::validate_and_summarize;
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Hard cap on a backup tar the agent may relay + the host stages ([RB3]). The tar is roughly
/// the DB's on-disk size (bounded by the RWO data disk); this ceiling fails a runaway/garbage
/// stream fast, well before it could exhaust host disk under the concurrency bound below.
pub const MAX_DB_BACKUP_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// A validated project id path component: non-empty, ≤63, `[a-z0-9-]` only — matches the
/// object-store service's `is_valid_project_id`, so a malformed id can never escape the root.
fn is_valid_project_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 63
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A backup id is `bkp_<ms>_<hex>` — only `[a-z0-9_]`, so it is a safe filename component.
fn is_valid_backup_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Make `dir`, whose parent exists, ours alone; one made before that was the rule is made so.
pub(crate) fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let made = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir);
    made.and_then(|()| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)))
        .with_context(|| format!("making {}", dir.display()))
}

pub struct BackupStore {
    root: PathBuf,
}

/// A streamed-but-not-yet-committed backup on disk. Dropping it without `commit` leaves the
/// `.tmp` behind for the next boot's sweep; call `discard` to remove it promptly.
pub struct StagedBackup {
    tmp: PathBuf,
    final_path: PathBuf,
    pub size_bytes: u64,
    /// SHA-256 of the bytes as they came, hex: what the off-host copy must still read from disk.
    pub sha256: String,
}

impl BackupStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("db-backups"),
        }
    }

    /// Keep everybody else out of all that is stored, however old.
    pub fn lock_down(&self) -> Result<()> {
        private_dir(&self.root)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn project_dir(&self, project_id: &str) -> Result<PathBuf> {
        if !is_valid_project_id(project_id) {
            anyhow::bail!("invalid project id for backup store");
        }
        Ok(self.root.join(project_id))
    }

    fn object_path(&self, project_id: &str, backup_id: &str) -> Result<PathBuf> {
        if !is_valid_backup_id(backup_id) {
            anyhow::bail!("invalid backup id");
        }
        Ok(self
            .project_dir(project_id)?
            .join(format!("{backup_id}.tar")))
    }

    /// Stream a backup tar off `reader` into a temp file next to its final path (same dir → the
    /// later rename is atomic), capping at `max_bytes` ([RB3]). Returns a [`StagedBackup`] the
    /// caller validates (see [`validate_and_summarize`]) then `commit`s. Never buffers in memory.
    pub async fn stage<R>(
        &self,
        project_id: &str,
        backup_id: &str,
        reader: &mut R,
        max_bytes: u64,
    ) -> Result<StagedBackup>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        use sha2::{Digest, Sha256};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = self.project_dir(project_id)?;
        private_dir(&self.root)?;
        private_dir(&dir)?;
        let final_path = self.object_path(project_id, backup_id)?;
        let tmp = dir.join(format!(".{backup_id}.tar.tmp"));
        // Stream to the tmp file; on ANY error remove the tmp so a failed/aborted pull can't leak
        // a partial multi-GiB file on the off-quota host disk (finding: .tmp leak).
        // Bound the whole pull's duration so a hostile guest can't slow-drip a stream past the
        // single-flight/stale window and leave an orphaned off-quota blob (adversarial-review
        // residual). Comfortably above a legit multi-GiB backup over the fast VM→host link, well
        // below Store::BACKUP_STALE_MS.
        let deadline = tokio::time::Instant::now() + STAGE_MAX_DURATION;
        let stream = async {
            let mut f = tokio::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .await
                .context("create backup tmp")?;
            let mut buf = vec![0u8; 64 * 1024];
            let mut size: u64 = 0;
            let mut sha = Sha256::new();
            loop {
                let n = tokio::time::timeout_at(deadline, reader.read(&mut buf))
                    .await
                    .map_err(|_| anyhow::anyhow!("backup stream stalled / exceeded time budget"))?
                    .context("read backup stream")?;
                if n == 0 {
                    break;
                }
                size += n as u64;
                if size > max_bytes {
                    anyhow::bail!("backup exceeds {max_bytes} bytes");
                }
                sha.update(&buf[..n]);
                f.write_all(&buf[..n]).await.context("write backup tmp")?;
            }
            f.flush().await.context("flush backup tmp")?;
            Ok::<_, anyhow::Error>((size, sha.finalize()))
        };
        match stream.await {
            Ok((size, sha)) => Ok(StagedBackup {
                tmp,
                final_path,
                size_bytes: size,
                sha256: sha.iter().map(|b| format!("{b:02x}")).collect(),
            }),
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                Err(e)
            }
        }
    }

    /// Validate a staged tar ([RB8]) off the async thread and return its manifest summary.
    /// Errs (⇒ discard) if the tar is truncated / has no `MANIFEST.json`.
    pub async fn validate(&self, staged: &StagedBackup) -> Result<String> {
        let tmp = staged.tmp.clone();
        tokio::task::spawn_blocking(move || validate_and_summarize(&tmp))
            .await
            .context("backup validation task join")?
    }

    /// Atomically publish a staged backup (rename tmp → final).
    pub async fn commit(&self, staged: StagedBackup) -> Result<()> {
        tokio::fs::rename(&staged.tmp, &staged.final_path)
            .await
            .context("publish backup")
    }

    /// Remove a staged-but-rejected backup's temp file.
    pub async fn discard(&self, staged: StagedBackup) {
        let _ = tokio::fs::remove_file(&staged.tmp).await;
    }

    /// Open a committed backup tar for reading (restore).
    pub async fn open_read(&self, project_id: &str, backup_id: &str) -> Result<tokio::fs::File> {
        let path = self.object_path(project_id, backup_id)?;
        tokio::fs::File::open(&path)
            .await
            .with_context(|| format!("open backup {}", path.display()))
    }

    /// Where a committed backup's tar lives (the off-host copy reads it from there; it may be
    /// pruned before then, and that copy is then skipped).
    pub fn committed_path(&self, project_id: &str, backup_id: &str) -> Result<PathBuf> {
        self.object_path(project_id, backup_id)
    }

    /// Whether a committed backup's tar is there. One that can't be looked at is taken to be.
    pub fn has_file(&self, project_id: &str, backup_id: &str) -> bool {
        let path = self.object_path(project_id, backup_id);
        path.is_ok_and(|p| p.try_exists().unwrap_or(true))
    }

    /// The ids of the backups whose tars are in the project's folder. An error if there is none.
    pub async fn committed(&self, project_id: &str) -> Result<HashSet<String>> {
        let dir = self.project_dir(project_id)?;
        let listing = || format!("list the backups in {}", dir.display());
        let mut entries = tokio::fs::read_dir(&dir).await.with_context(listing)?;
        let mut ids = HashSet::new();
        while let Some(e) = entries.next_entry().await.with_context(listing)? {
            let name = e.file_name();
            let id = name.to_str().and_then(|n| n.strip_suffix(".tar"));
            ids.extend(id.filter(|id| is_valid_backup_id(id)).map(String::from));
        }
        Ok(ids)
    }

    /// Delete one committed backup (retention / on-demand prune).
    pub async fn delete(&self, project_id: &str, backup_id: &str) -> Result<()> {
        let path = self.object_path(project_id, backup_id)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).context("delete backup"),
        }
    }
}

/// Total wall-clock budget for streaming one backup tar off the agent. Bounds a slow-drip /
/// stalled pull so it can't outlive the single-flight window (< `Store::BACKUP_STALE_MS` = 30m)
/// and orphan a committed off-quota blob.
const STAGE_MAX_DURATION: std::time::Duration = std::time::Duration::from_secs(15 * 60);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A unique scratch dir under the system temp, removed by the returned guard on drop.
    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new() -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let p = std::env::temp_dir().join(format!(
                "jkbase-backup-test-{}-{}",
                std::process::id(),
                nanos ^ (N.fetch_add(1, Ordering::Relaxed) as u128)
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Whatever modes an older server left below.
    #[test]
    fn at_boot_nobody_else_can_reach_old_backups() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = BackupStore::new(dir.path());
        std::fs::create_dir(store.root()).unwrap();
        let old = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(store.root(), old).unwrap();
        for _ in 0..2 {
            store.lock_down().unwrap();
            let mode = store.root().metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
            // And where there is none yet.
            std::fs::remove_dir(store.root()).unwrap();
        }
    }

    #[test]
    fn rejects_bad_ids() {
        let s = BackupStore::new(Path::new("/tmp/x"));
        assert!(s.object_path("../etc", "bkp_1_a").is_err());
        assert!(s.object_path("proj", "../evil").is_err());
        assert!(s.object_path("proj", "bkp_1_ab").is_ok());
        assert!(!is_valid_project_id(""));
        assert!(!is_valid_backup_id("bkp/evil"));
        assert!(is_valid_backup_id("bkp_123_deadbeef"));
    }

    #[tokio::test]
    async fn stage_commit_read_delete_roundtrip() {
        let dir = TmpDir::new();
        let store = BackupStore::new(dir.path());
        let mut src = std::io::Cursor::new(b"hello-tar-bytes".to_vec());
        let staged = store
            .stage("proj-a", "bkp_1_aa", &mut src, 1024)
            .await
            .unwrap();
        assert_eq!(staged.size_bytes, 15);
        use sha2::{Digest, Sha256};
        let sha256 = format!("{:x}", Sha256::digest(b"hello-tar-bytes"));
        assert_eq!(staged.sha256, sha256);
        store.commit(staged).await.unwrap();
        let mut f = store.open_read("proj-a", "bkp_1_aa").await.unwrap();
        use tokio::io::AsyncReadExt;
        let mut got = Vec::new();
        f.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"hello-tar-bytes");
        store.delete("proj-a", "bkp_1_aa").await.unwrap();
        assert!(store.open_read("proj-a", "bkp_1_aa").await.is_err());
        // Idempotent delete.
        store.delete("proj-a", "bkp_1_aa").await.unwrap();
    }

    /// Also where an older server left them open to everybody.
    #[tokio::test]
    async fn only_we_can_read_backups() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TmpDir::new();
        let (root, project) = (
            dir.path().join("db-backups"),
            dir.path().join("db-backups/p"),
        );
        std::fs::create_dir_all(&project).unwrap();
        for d in [&root, &project] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let store = BackupStore::new(dir.path());
        let staged = stage_tar(&store, "bkp_1_a", b"x".to_vec()).await;
        store.commit(staged).await.unwrap();
        let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&root), mode(&project)), (0o700, 0o700));
        assert_eq!(mode(&project.join("bkp_1_a.tar")), 0o600);
    }

    #[tokio::test]
    async fn stage_enforces_cap() {
        let dir = TmpDir::new();
        let store = BackupStore::new(dir.path());
        let mut src = std::io::Cursor::new(vec![0u8; 4096]);
        assert!(store.stage("p", "bkp_1_a", &mut src, 1024).await.is_err());
    }

    async fn stage_tar(store: &BackupStore, id: &str, bytes: Vec<u8>) -> StagedBackup {
        let mut src = std::io::Cursor::new(bytes);
        store.stage("p", id, &mut src, 1 << 20).await.unwrap()
    }
}

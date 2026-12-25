//! Message bodies on disk, one file each, named by message id: what both inbound spools
//! ([`super::spool`], [`super::mailbox::spool`]) keep beside their envelope stores.
//!
//! A write is durable when it returns: temp name → fsync → rename → fsync the directory. The
//! envelope is committed after it, so a crash leaves at worst a body that no envelope names, never
//! answered `250`; [`Bodies::sweep`] removes those at open.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

const BODIES: &str = "bodies";
/// `in_` + hex, as [`new_in_id`] mints and the server's ledger checks.
const MAX_IN_ID: usize = 64;

/// A fresh message id: `in_` + 32 hex.
pub fn new_in_id() -> String {
    format!("in_{}", crate::random_hex(16))
}

pub(super) fn valid_in_id(id: &str) -> bool {
    id.len() <= MAX_IN_ID
        && id
            .strip_prefix("in_")
            .is_some_and(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

pub(super) struct Bodies {
    dir: PathBuf,
}

impl Bodies {
    /// `spool/bodies`, created if absent.
    pub fn open(spool: &Path) -> anyhow::Result<Self> {
        let dir = spool.join(BODIES);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Bodies { dir })
    }

    fn path(&self, in_id: &str) -> PathBuf {
        self.dir.join(in_id)
    }

    /// Remove every file that isn't the body of a `live` message.
    pub fn sweep(&self, live: &BTreeSet<String>) -> anyhow::Result<()> {
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if valid_in_id(&name) && live.contains(&name) {
                continue;
            }
            // A temp file, or a body whose envelope never committed: never answered `250`.
            tracing::warn!(file = %name, "inbound spool: removing a body without envelope");
            std::fs::remove_file(entry.path())?;
        }
        fsync_dir(&self.dir)?;
        Ok(())
    }

    /// `Ok` = durable. On `Err` nothing is left behind.
    pub async fn write(&self, in_id: &str, message: Vec<u8>) -> std::io::Result<()> {
        let path = self.path(in_id);
        let dir = self.dir.clone();
        let tmp = dir.join(format!(".tmp-{in_id}"));
        tokio::task::spawn_blocking(move || {
            let r = (|| {
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)?;
                f.write_all(&message)?;
                f.sync_all()?;
                std::fs::rename(&tmp, &path)?;
                fsync_dir(&dir).inspect_err(|_| {
                    let _ = std::fs::remove_file(&path);
                })
            })();
            if r.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            r
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub async fn read(&self, in_id: &str) -> std::io::Result<Vec<u8>> {
        tokio::fs::read(self.path(in_id)).await
    }

    /// One that is gone already is fine.
    pub async fn remove(&self, in_id: &str) -> std::io::Result<()> {
        match tokio::fs::remove_file(self.path(in_id)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

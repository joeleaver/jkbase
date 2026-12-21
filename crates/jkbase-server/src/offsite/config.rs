//! `--backup-config`: the root-owned TOML that turns off-host backups on. Everything is checked
//! at boot and any fault stops the server (fail closed): a host that silently isn't backing up
//! is found only when a restore is needed.
//!
//! ```toml
//! endpoint = "https://s3.us-east-va.io.cloud.ovh.us"
//! region = "us-east-va"
//! bucket = "jkbase-backups-…"
//! credentials_file = "/etc/jkbase/backup-s3.env"   # AWS_ACCESS_KEY_ID= / AWS_SECRET_ACCESS_KEY=, 0600
//! host_key_file = "/etc/jkbase/host.key"           # jkbase_seal::HostKey, root-only
//! keeper_recipient = "age1pq1…"                    # public: copy records are opened by these two
//! recovery_recipient = "age1pq1…"
//! work_dir = "/var/jkbase/offsite"                 # ours alone: boot refuses one holding other files
//! storage_class = "infrequent-access"              # or "standard"
//! ```
//!
//! - **The file is trusted config** (P0-OFF-CFG-1): it names where every project's data goes.
//!   One its owner isn't us, or that group or other may write, is refused.
//! - **Secrets stay in their own files** (the key pair, the host key), each refused if anyone
//!   else may read it, and never logged: nothing here prints a key or the config's values.
//! - **Never our own object store**: the endpoint may not be `storage.<domain>` (backing the
//!   store up into itself is circular).

use super::keys::BackupKeys;
use crate::key_pair_file::read_key_pair;
use anyhow::{Context, Result, bail};
use jkbase_backup::Sender;
use jkbase_s3::{S3Client, S3Config, StorageClass};
use jkbase_seal::{HostKey, Recipient};
use serde::Deserialize;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    endpoint: String,
    region: String,
    bucket: String,
    credentials_file: PathBuf,
    host_key_file: PathBuf,
    keeper_recipient: String,
    recovery_recipient: String,
    work_dir: PathBuf,
    #[serde(default)]
    storage_class: Class,
}

#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
enum Class {
    /// Nightly copies: kept 30 days at least, so the cheaper class with a 30-day minimum.
    #[default]
    InfrequentAccess,
    Standard,
}

/// Everything the backup job needs, checked.
pub(crate) struct Setup {
    pub(crate) sender: Sender,
    /// Shared with the rest of the server ([`super::Offsite::keys`]): one load, one copy.
    pub(crate) keys: Arc<BackupKeys>,
    pub(crate) work_dir: PathBuf,
}

/// Names of the files the job leaves in `work_dir` (snapshots, and the temp files
/// `jkbase-backup` seals into): the only ones it may hold at start-up, which removes them.
pub(crate) const SNAPSHOT_PREFIX: &str = "control-store-";
const TEMPFILE_PREFIX: &str = ".tmp";

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and can't fail.
    unsafe { libc::geteuid() }
}

/// Load and check the config at `path`. `domain` is the platform's (`--domain`).
pub(crate) fn load(path: &Path, domain: &str) -> Result<Setup> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("backup config {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("backup config {} is not a regular file", path.display());
    }
    if meta.uid() != euid() || meta.mode() & 0o022 != 0 {
        bail!(
            "backup config {} must be owned by this server's user and writable by no one else",
            path.display()
        );
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading backup config {}", path.display()))?;
    let cfg: ConfigFile = toml::from_str(&text)
        .with_context(|| format!("parsing backup config {}", path.display()))?;
    from_file(cfg, domain).with_context(|| format!("backup config {}", path.display()))
}

fn from_file(cfg: ConfigFile, domain: &str) -> Result<Setup> {
    for (name, p) in [
        ("credentials_file", &cfg.credentials_file),
        ("host_key_file", &cfg.host_key_file),
        ("work_dir", &cfg.work_dir),
    ] {
        if !p.is_absolute() {
            bail!("{name} must be an absolute path");
        }
    }
    let keys = read_key_pair(&cfg.credentials_file, "backup S3")?;
    let host_key = HostKey::load(&cfg.host_key_file)
        .with_context(|| format!("host key {}", cfg.host_key_file.display()))?;
    let keeper: Recipient = cfg.keeper_recipient.parse().context("keeper_recipient")?;
    let recovery: Recipient = cfg
        .recovery_recipient
        .parse()
        .context("recovery_recipient")?;
    if keeper.to_string() == recovery.to_string() {
        bail!("keeper_recipient and recovery_recipient must be different keys");
    }
    prepare_work_dir(&cfg.work_dir)?;
    let s3 = S3Client::new(S3Config {
        endpoint: cfg.endpoint,
        region: cfg.region,
        bucket: cfg.bucket,
        access_key: keys.access_key_id,
        secret_key: keys.secret_access_key.to_string(),
        allow_http: false,
        forbid_host: Some(format!("storage.{domain}")),
    })
    .context("backup S3 endpoint")?;
    let class = match cfg.storage_class {
        Class::InfrequentAccess => StorageClass::InfrequentAccess,
        Class::Standard => StorageClass::Standard,
    };
    let sender = Sender::new(
        s3,
        vec![keeper, recovery.clone()],
        class,
        cfg.work_dir.clone(),
    )?;
    Ok(Setup {
        sender,
        keys: Arc::new(BackupKeys { host_key, recovery }),
        work_dir: cfg.work_dir,
    })
}

/// Make `dir` (0700, ours, a real directory) and remove what an interrupted run left in it.
/// A directory holding anything not named like our own files is refused untouched, neither
/// chmodded nor swept: a mistyped path to a shared directory fails the boot, never empties it.
fn prepare_work_dir(dir: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("work_dir {}", dir.display()))?;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() || meta.uid() != euid() {
        bail!(
            "work_dir {} must be a directory owned by this server's user",
            dir.display()
        );
    }
    let mut ours = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let named_ours = name
            .to_str()
            .is_some_and(|n| n.starts_with(SNAPSHOT_PREFIX) || n.starts_with(TEMPFILE_PREFIX));
        if !named_ours || !entry.file_type()?.is_file() {
            bail!(
                "work_dir {} holds {:?}, which the backup job didn't make; give it a directory \
                 of its own",
                dir.display(),
                name
            );
        }
        ours.push(entry.path());
    }
    // Snapshots hold every secret in the control store: nobody else may even list them.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    for path in ours {
        std::fs::remove_file(&path)
            .with_context(|| format!("removing stale {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;

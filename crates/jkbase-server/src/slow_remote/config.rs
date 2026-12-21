//! The slow tier's targets: a root-owned TOML naming each provider copy. Checked in full when
//! loaded, and any fault is an error (fail closed). A host that quietly moved objects to one
//! copy fewer than configured would advertise a promise it doesn't keep.
//!
//! ```toml
//! work_dir = "/var/jkbase/slow-tier"     # sealed temp files; ours alone, 0700
//!
//! [[target]]                             # reads try targets in this order
//! name = "use"
//! endpoint = "https://s3.us-east-va.io.cloud.ovh.us"
//! region = "us-east-va"
//! bucket = "jkb-slow-use"
//! credentials_file = "/etc/jkbase/slow-use-s3.env"   # AWS_ACCESS_KEY_ID= / AWS_SECRET_ACCESS_KEY=, 0600
//! ```
//!
//! - **The file is trusted config**: it names where every tenant's slow objects go. One whose
//!   owner isn't us, or that group or other may write, is refused.
//! - **One copy for now, the list is config** (Joe, 2026-12-18): a single target in Virginia
//!   (`us-east-va`); a second region is a config change later. Each object goes to every
//!   target, and a move that can't reach one of them doesn't happen. With one copy, a
//!   provider loss after the local copy is released is a data loss: the customer promise says
//!   so (`docs/cold-storage-tier-design.md`).
//! - **A target name is recorded in every index row that names a copy** (`RemoteCopy::target`).
//!   Renaming one strands those copies: reads skip a target that isn't configured, and the
//!   drainer leaves its deletes queued. Never rename or remove a target that holds copies.
//! - **Never our own object store**: an endpoint on `storage.<domain>` is refused.
//! - Secrets stay in their credentials files and are never logged.

use crate::key_pair_file::read_key_pair;
use anyhow::{Context, Result, bail};
use jkbase_s3::{S3Client, S3Config};
use serde::Deserialize;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Most copies a config may name. More would only multiply cost.
pub(crate) const MAX_TARGETS: usize = 4;
/// Segments over this go up in [`PART`]-byte parts, so a dropped connection re-sends one part.
const MULTIPART_ABOVE: u64 = 128 << 20;
const PART: u64 = 128 << 20;
/// What the mover's temp files are called, the only names [`prepare_work_dir`] may remove.
pub(crate) const TEMP_PREFIX: &str = ".seal-";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    work_dir: PathBuf,
    #[serde(default, rename = "target")]
    targets: Vec<TargetFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetFile {
    name: String,
    endpoint: String,
    region: String,
    bucket: String,
    credentials_file: PathBuf,
}

/// One configured copy.
pub(crate) struct Target {
    /// Recorded in index rows as `RemoteCopy::target`.
    pub(crate) name: String,
    pub(crate) client: S3Client,
}

/// Every configured copy, in read-preference order, and the mover's work dir.
pub(crate) struct SlowTargets {
    targets: Vec<Target>,
    work_dir: PathBuf,
}

impl SlowTargets {
    /// Targets already built (tests, and [`load`]). Names are checked as [`load`] checks them;
    /// `work_dir` must exist.
    pub(crate) fn new(targets: Vec<Target>, work_dir: PathBuf) -> Result<Self> {
        if targets.is_empty() || targets.len() > MAX_TARGETS {
            bail!("between 1 and {MAX_TARGETS} slow-tier targets are needed");
        }
        for (i, t) in targets.iter().enumerate() {
            check_name(&t.name)?;
            if targets[..i].iter().any(|o| o.name == t.name) {
                bail!("target {:?} is named twice", t.name);
            }
        }
        Ok(Self { targets, work_dir })
    }

    pub(crate) fn targets(&self) -> &[Target] {
        &self.targets
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Target> {
        self.targets.iter().find(|t| t.name == name)
    }

    /// Where a target sits in read order; `None` for one no longer configured.
    pub(crate) fn rank(&self, name: &str) -> Option<usize> {
        self.targets.iter().position(|t| t.name == name)
    }

    pub(crate) fn work_dir(&self) -> &Path {
        &self.work_dir
    }
}

/// Short, plain names: they are stored in every index row naming a copy and in the control
/// store's delete queue (whose limit is 64).
pub(crate) fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !ok {
        bail!("target name {name:?} must be 1 to 32 of [a-z0-9-]");
    }
    Ok(())
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and can't fail.
    unsafe { libc::geteuid() }
}

/// Load and check the config at `path`. `domain` is the platform's (`--domain`): an endpoint
/// on `storage.<domain>` is refused.
pub(crate) fn load(path: &Path, domain: &str) -> Result<SlowTargets> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("slow-tier config {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("slow-tier config {} is not a regular file", path.display());
    }
    if meta.uid() != euid() || meta.mode() & 0o022 != 0 {
        bail!(
            "slow-tier config {} must be owned by this server's user and writable by no one else",
            path.display()
        );
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading slow-tier config {}", path.display()))?;
    let cfg: ConfigFile = toml::from_str(&text)
        .with_context(|| format!("parsing slow-tier config {}", path.display()))?;
    from_file(cfg, domain).with_context(|| format!("slow-tier config {}", path.display()))
}

fn from_file(cfg: ConfigFile, domain: &str) -> Result<SlowTargets> {
    if !cfg.work_dir.is_absolute() {
        bail!("work_dir must be an absolute path");
    }
    let mut targets = Vec::with_capacity(cfg.targets.len());
    for (i, t) in cfg.targets.iter().enumerate() {
        check_name(&t.name)?;
        if cfg.targets[..i]
            .iter()
            .any(|o| o.endpoint == t.endpoint && o.bucket == t.bucket)
        {
            bail!(
                "target {:?} names the same bucket as another: two copies in one place are one",
                t.name
            );
        }
        if !t.credentials_file.is_absolute() {
            bail!(
                "target {:?}: credentials_file must be an absolute path",
                t.name
            );
        }
        let keys = read_key_pair(&t.credentials_file, "slow-tier S3")?;
        let client = S3Client::new(S3Config {
            endpoint: t.endpoint.clone(),
            region: t.region.clone(),
            bucket: t.bucket.clone(),
            access_key: keys.access_key_id,
            secret_key: keys.secret_access_key.to_string(),
            allow_http: false,
            forbid_host: Some(format!("storage.{domain}")),
        })
        .and_then(|c| c.with_multipart(MULTIPART_ABOVE, PART))
        .with_context(|| format!("target {:?}", t.name))?;
        targets.push(Target {
            name: t.name.clone(),
            client,
        });
    }
    let built = SlowTargets::new(targets, cfg.work_dir.clone())?;
    prepare_work_dir(&cfg.work_dir)?;
    Ok(built)
}

/// Make `dir` (0700, ours, a real directory) and remove the temp files an interrupted pass
/// left. A directory holding anything else is refused untouched: a mistyped path to a shared
/// directory fails the load, never empties it.
pub(crate) fn prepare_work_dir(dir: &Path) -> Result<()> {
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
        let named_ours = name.to_str().is_some_and(|n| n.starts_with(TEMP_PREFIX));
        if !named_ours || !entry.file_type()?.is_file() {
            bail!(
                "work_dir {} holds {:?}, which the mover didn't make; give it a directory of \
                 its own",
                dir.display(),
                name
            );
        }
        ours.push(entry.path());
    }
    // Sealed copies are ciphertext, but who moves what, and how much, is still no one's business.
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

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
//! keeper_report_key = "…"                          # optional: `jkbase-keeper new-key --kind signing`
//! keeper_report_dir = "/var/lib/jkbase-keeper/reports" # the default
//! watch_token_sha256 = "…"                         # optional: lets the outside check read the alerts
//! read_limit_mb_per_s = 5                          # the default; 1 to 1000: see below
//! file_charge_mb = 4                               # the default; 0 to 100: see below
//! offer_disk_backups = false                       # the default: see below
//! set_aside_items = []                             # `<item>@<time>`: docs/keeper.md, "Not in the catalogue"
//!
//! [hourly]                                         # optional: no section, no hourly copies
//! bucket = "jkbase-backups-hourly-…"               # Standard class, a 2-day default lock
//! credentials_file = "/etc/jkbase/backup-hourly-s3.env" # its own key; policy: see below
//! # endpoint, region: default to the nightly bucket's
//! ```
//!
//! - **The file is trusted config** (P0-OFF-CFG-1): it names where every project's data goes.
//!   One its owner isn't us, or that group or other may write, is refused.
//! - **Secrets stay in their own files** (the key pair, the host key), each refused if anyone
//!   else may read it, and never logged: nothing here prints a key or the config's values.
//! - **The keeper's reports are taken in only with `keeper_report_key`**, its public signing key.
//!   Without it the server runs, says so, and calls no copy good ([`super::watch`]).
//!   `watch_token_sha256` is the SHA-256 in hex of a random token the check outside the server
//!   shows (`GET /backup/watch`): the token itself is never on this machine. Set without the key it
//!   is told of an alert, not that all is well.
//! - **`read_limit_mb_per_s` holds for the whole job**: whatever it reads of this server's disk to
//!   back it up, all of it together, in the first round and every later one, at that many million
//!   bytes a second. Tenants' VMs snapshot to the same disks, and the idle priority alone
//!   ([`jkbase_pace::priority`]) doesn't keep a steady read out of their way. A read counts whether or
//!   not memory served it, so a file sent counts about three times (read, hashed, uploaded). What
//!   the limit costs is time: see [`super::lanes`]. There is no "none": 0 is refused, and where the
//!   disks can take more, say how much. Restores aren't limited.
//! - **`file_charge_mb` counts against that limit too**, besides the bytes read, for the commits
//!   that sending object files takes: four, each flushed to disk, and some 26 small writes to the
//!   server's own stores with them, however small the file is (six for one that replaces one sent
//!   before, which pays no more). Files of up to 8 MB together share them, 16 at most
//!   (`super::send_group`): the first counts the whole charge, each other an eighth of it, as one
//!   more adds two or three writes if the files' names follow each other, more as an index grows,
//!   and about two or three times that if they are scattered or long. A hard disk (or a mirrored
//!   pair) does 100 to 150 such writes a second for everyone together. At 4 MB and 5 MB/s the
//!   smallest files go at 1.25 a second alone and 7 together, some 30 to 40 writes a second either
//!   way: a quarter to a third of it, but half or more with scattered names. The two settings go
//!   together: twice the read limit is also twice the files a second. Where the stores are on an
//!   SSD, 0 turns it off.
//! - **`offer_disk_backups` lets owners turn on backups of their apps' data disks**
//!   ([`super::disk_round`]). Off, nobody is shown them and no app's disk is copied, one turned on before
//!   included: its copies stay as they are and nothing is billed for the nights without one,
//!   and the watch calls none of them late. A frozen
//!   disk is read at 30 MB/s, outside `read_limit_mb_per_s`: its snapshot costs the app more than that
//!   the longer it lives. A server from before this setting refuses a config that has it: take it out
//!   before going back to one. Before it, or mailboxes, are turned on the bucket must have
//!   its rule for unfinished uploads, which the server can't check (docs/cold-storage-tier-design.md, "Setting up a backup
//!   bucket"). **Mail servers' disks are copied with it on or off.**
//! - **Never our own object store**: the endpoint may not be `storage.<domain>` (backing the
//!   store up into itself is circular).
//! - **The hourly bucket is another bucket with another key** (design, "The life of a
//!   copy"): its 2-day lock is the bucket's own default, which the server can't choose, so
//!   the same bucket (or a key that can write the nightly one) would put short-lived copies
//!   among the 30-day ones. Its copies are always sent as Standard (no minimum storage).
//!   Endpoints are compared as URLs (scheme and host case, default port, trailing `/`), so
//!   no spelling of the nightly bucket passes for another.
//! - **Each bucket's lock is checked before any copy** ([`check_lock`]): Object Lock on,
//!   Compliance mode, 30 days nightly and 2 hourly by default. A bucket that drifted from
//!   that would keep copies shorter, or let them be deleted, while the keeper counts on them;
//!   the worker sends that bucket nothing until it is fixed.
//! - **Each key's policy** names its own bucket exactly (`arn:aws:s3:::<bucket>` and
//!   `arn:aws:s3:::<bucket>/*`), never a wildcard. Allow `s3:PutObject`, `s3:GetObject`,
//!   `s3:ListBucket`, `s3:ListBucketVersions` (the listing check before a record names a file)
//!   and `s3:GetBucketObjectLockConfiguration` (the lock check); deny `s3:PutObjectRetention`
//!   and `s3:PutObjectLegalHold`. Without the lock check's nothing is sent to that bucket;
//!   without the listing's no index is copied.

use super::keys::BackupKeys;
use super::watch::ReportsSetup;
use anyhow::{Context, Result, bail};
use jkbase_backup::{ItemId, Sender};
use jkbase_pace::ReadLimit;
use jkbase_s3::{S3Client, S3Config, StorageClass};
use jkbase_seal::{HostKey, Recipient};
use jkbase_secret_file::key_pair::read_key_pair;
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
    keeper_report_key: Option<String>,
    keeper_report_dir: Option<PathBuf>,
    watch_token_sha256: Option<String>,
    #[serde(default = "default_read_limit")]
    read_limit_mb_per_s: u64,
    #[serde(default = "default_file_charge")]
    file_charge_mb: u64,
    #[serde(default)]
    offer_disk_backups: bool,
    #[serde(default)]
    set_aside_items: Vec<String>,
    #[serde(default)]
    hourly: Option<HourlyFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HourlyFile {
    endpoint: Option<String>,
    region: Option<String>,
    bucket: String,
    credentials_file: PathBuf,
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
    /// Bytes an object file sent alone counts against the read limit besides those read.
    pub(crate) file_charge: u64,
    /// Whether data disks may be backed up at all.
    pub(crate) offer_disk_backups: bool,
    /// The `[hourly]` bucket's, if configured: hourly index and control-store copies.
    pub(crate) hourly: Option<Sender>,
    /// Shared with the rest of the server ([`super::Offsite::keys`]): one load, one copy.
    pub(crate) keys: Arc<BackupKeys>,
    pub(crate) work_dir: PathBuf,
    pub(crate) reports: ReportsSetup,
}

fn default_read_limit() -> u64 {
    5
}

/// The most `read_limit_mb_per_s` may say: past any disk here, so more is a slip of the unit.
const MAX_READ_LIMIT: u64 = 1000;

/// The job's one read limit, which both senders and all that is read for them share.
fn read_limit(cfg: &ConfigFile) -> Result<ReadLimit> {
    let mb = cfg.read_limit_mb_per_s;
    if !(1..=MAX_READ_LIMIT).contains(&mb) {
        bail!(
            "read_limit_mb_per_s must be from 1 to {MAX_READ_LIMIT} (MB a second), not {mb}; \
             there is no value for no limit"
        );
    }
    Ok(ReadLimit::bytes_per_sec(mb * 1_000_000))
}

fn default_file_charge() -> u64 {
    4
}

/// The most `file_charge_mb` may say: at the slowest read limit that is a wait of under two
/// minutes for a file sent alone, five for 16 together; more is a slip of the unit.
const MAX_FILE_CHARGE: u64 = 100;

/// `file_charge_mb`, in bytes.
fn file_charge(cfg: &ConfigFile) -> Result<u64> {
    let mb = cfg.file_charge_mb;
    if mb > MAX_FILE_CHARGE {
        bail!("file_charge_mb must be from 0 (off) to {MAX_FILE_CHARGE} (MB a file), not {mb}");
    }
    Ok(mb * 1_000_000)
}

/// Where the keeper leaves its reports unless its config says otherwise.
const KEEPER_REPORT_DIR: &str = "/var/lib/jkbase-keeper/reports";

/// Names of what the job leaves in `work_dir` (snapshots, and the temp files and directories
/// `jkbase-backup` seals and checks in): the only ones it may hold at start-up, which removes them.
pub(crate) const SNAPSHOT_PREFIX: &str = "control-store-";
/// Index copies staged for sending; the engine builds each in `.<name>.tmp-…` beside it.
pub(crate) const INDEX_PREFIX: &str = "index-";
const INDEX_TEMP_PREFIX: &str = ".index-";
const TEMPFILE_PREFIX: &str = ".tmp";

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and can't fail.
    unsafe { libc::geteuid() }
}

/// Load and check the config at `path`. `domain` is the platform's (`--domain`).
pub(crate) fn load(path: &Path, domain: &str) -> Result<Setup> {
    from_file(read_file(path)?, domain).with_context(|| format!("backup config {}", path.display()))
}

/// What a hand restore reads of the config: the buckets, and where the host key is. Neither the
/// host key (a restore with the recovery key may have none) nor the work dir is touched.
pub(crate) struct RestoreSetup {
    pub(crate) nightly: S3Client,
    pub(crate) hourly: Option<S3Client>,
    pub(crate) host_key_file: PathBuf,
    /// The public half of the recovery key the copies were made for.
    pub(crate) recovery: Recipient,
}

/// [`load`] for a hand restore. `allow_http` is for tests, whose provider is in-process.
pub(crate) fn load_for_restore(
    path: &Path,
    domain: &str,
    allow_http: bool,
) -> Result<RestoreSetup> {
    let cfg = read_file(path)?;
    let (nightly, hourly) = check_paths(&cfg)
        .and_then(|()| clients(&cfg, domain, allow_http))
        .with_context(|| format!("backup config {}", path.display()))?;
    let recovery = cfg
        .recovery_recipient
        .parse()
        .context("recovery_recipient")?;
    Ok(RestoreSetup {
        nightly,
        hourly,
        host_key_file: cfg.host_key_file,
        recovery,
    })
}

fn read_file(path: &Path) -> Result<ConfigFile> {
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
    toml::from_str(&text).with_context(|| format!("parsing backup config {}", path.display()))
}

fn check_paths(cfg: &ConfigFile) -> Result<()> {
    for (name, p) in [
        ("credentials_file", &cfg.credentials_file),
        ("host_key_file", &cfg.host_key_file),
        ("work_dir", &cfg.work_dir),
    ] {
        if !p.is_absolute() {
            bail!("{name} must be an absolute path");
        }
    }
    if let Some(h) = &cfg.hourly
        && !h.credentials_file.is_absolute()
    {
        bail!("hourly credentials_file must be an absolute path");
    }
    Ok(())
}

/// The nightly bucket's client, and the hourly one's if configured.
fn clients(
    cfg: &ConfigFile,
    domain: &str,
    allow_http: bool,
) -> Result<(S3Client, Option<S3Client>)> {
    let forbid_host = Some(format!("storage.{domain}"));
    let keys = read_key_pair(&cfg.credentials_file, "backup S3")?;
    let hourly = match &cfg.hourly {
        None => None,
        Some(h) => {
            let endpoint = h.endpoint.as_ref().unwrap_or(&cfg.endpoint);
            if same_bucket((endpoint, &h.bucket), (&cfg.endpoint, &cfg.bucket))? {
                bail!("the hourly bucket must not be the nightly one");
            }
            let hkeys = read_key_pair(&h.credentials_file, "hourly backup S3")?;
            if hkeys.access_key_id == keys.access_key_id {
                bail!("the hourly bucket needs credentials of its own");
            }
            let s3 = S3Client::new(S3Config {
                endpoint: endpoint.clone(),
                region: h.region.as_ref().unwrap_or(&cfg.region).clone(),
                bucket: h.bucket.clone(),
                access_key: hkeys.access_key_id,
                secret_key: hkeys.secret_access_key.to_string(),
                allow_http,
                forbid_host: forbid_host.clone(),
            })
            .context("hourly backup S3 endpoint")?;
            Some(s3)
        }
    };
    let nightly = S3Client::new(S3Config {
        endpoint: cfg.endpoint.clone(),
        region: cfg.region.clone(),
        bucket: cfg.bucket.clone(),
        access_key: keys.access_key_id,
        secret_key: keys.secret_access_key.to_string(),
        allow_http,
        forbid_host,
    })
    .context("backup S3 endpoint")?;
    Ok((nightly, hourly))
}

fn from_file(cfg: ConfigFile, domain: &str) -> Result<Setup> {
    check_paths(&cfg)?;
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
    let reports = reports(&cfg)?;
    let limit = read_limit(&cfg)?;
    let file_charge = file_charge(&cfg)?;
    let (nightly, hourly) = clients(&cfg, domain, false)?;
    prepare_work_dir(&cfg.work_dir)?;
    let hourly = hourly
        .map(|s3| {
            let recipients = vec![keeper.clone(), recovery.clone()];
            Sender::new(s3, recipients, StorageClass::Standard, cfg.work_dir.clone())
                .map(|s| s.with_read_limit(limit.clone()))
        })
        .transpose()?;
    let class = match cfg.storage_class {
        Class::InfrequentAccess => StorageClass::InfrequentAccess,
        Class::Standard => StorageClass::Standard,
    };
    let sender = Sender::new(
        nightly,
        vec![keeper, recovery.clone()],
        class,
        cfg.work_dir.clone(),
    )?
    .with_read_limit(limit);
    Ok(Setup {
        sender,
        file_charge,
        offer_disk_backups: cfg.offer_disk_backups,
        hourly,
        keys: Arc::new(BackupKeys { host_key, recovery }),
        work_dir: cfg.work_dir,
        reports,
    })
}

fn sha256_from_hex(text: &str) -> Option<[u8; 32]> {
    let mut out = [0; 32];
    // `from_str_radix` would also take a sign.
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    for (byte, at) in out.iter_mut().zip((0..64).step_by(2)) {
        *byte = u8::from_str_radix(&text[at..at + 2], 16).ok()?;
    }
    Some(out)
}

/// What the config says of the keeper's reports. A key, token or path that can't be right is
/// refused: with it, the reports would be too, for days, before anyone was told.
fn reports(cfg: &ConfigFile) -> Result<ReportsSetup> {
    let key = cfg.keeper_report_key.as_ref().map(|k| k.parse());
    let key = key.transpose().context("keeper_report_key")?;
    if key.is_none() && cfg.keeper_report_dir.is_some() {
        bail!("keeper_report_dir says nothing without keeper_report_key");
    }
    let dir = cfg.keeper_report_dir.clone();
    let dir = dir.unwrap_or_else(|| KEEPER_REPORT_DIR.into());
    if !dir.is_absolute() {
        bail!("keeper_report_dir must be an absolute path");
    }
    let token = cfg.watch_token_sha256.as_deref().map(|t| {
        sha256_from_hex(t).context("watch_token_sha256 must be the 64 hex digits of a SHA-256")
    });
    let set_aside = cfg.set_aside_items.iter().map(|text| {
        let (item, at) = text.split_once('@').unwrap_or_default();
        let item = ItemId::from_hex(item).ok();
        item.zip(at.parse().ok()).with_context(|| {
            format!("set_aside_items: {text:?} is not `<item>@<time>` as `jkbase backup-status` gives it")
        })
    });
    Ok(ReportsSetup {
        key,
        dir,
        bucket: cfg.bucket.clone(),
        watch_token_sha256: token.transpose()?,
        set_aside: set_aside.collect::<Result<_>>()?,
    })
}

/// Whether two `(endpoint, bucket)` pairs name the same bucket: endpoints compared as URLs,
/// buckets without case (S3 names are lowercase; a provider folding case is the same one).
fn same_bucket(a: (&str, &str), b: (&str, &str)) -> Result<bool> {
    let url = |e: &str| -> Result<String> {
        let u = reqwest::Url::parse(e).with_context(|| format!("endpoint {e:?}"))?;
        let host = u.host_str().context("endpoint without a host")?;
        Ok(format!(
            "{}://{}:{}{}",
            u.scheme(),
            host.to_ascii_lowercase(),
            u.port_or_known_default().unwrap_or(0),
            u.path().trim_end_matches('/')
        ))
    };
    Ok(url(a.0)? == url(b.0)? && a.1.eq_ignore_ascii_case(b.1))
}

/// Default retention each bucket must hold its copies for (design, "The life of a copy").
pub(crate) const NIGHTLY_LOCK_DAYS: u64 = 30;
pub(crate) use jkbase_control::store::HOURLY_LOCK_DAYS;

/// Refuse `sender`'s bucket unless its Object Lock is on, in Compliance mode, with a default
/// retention of `days`: what every copy's safety rests on (module docs). Asked of the provider,
/// so the worker runs it before its first round and again after a failure. A provider that
/// won't say is an error of its own, never reported as a wrong lock.
pub(crate) async fn check_lock(sender: &Sender, days: u64) -> Result<()> {
    let lock = sender
        .bucket_lock()
        .await
        .with_context(|| format!("couldn't read bucket {}'s Object Lock", sender.bucket()))?;
    let ok = lock.enabled && lock.mode.as_deref() == Some("COMPLIANCE") && lock.days == Some(days);
    if !ok {
        bail!(
            "bucket {} must have Object Lock on, in COMPLIANCE mode, with a {days}-day default \
             retention; it has {lock:?}",
            sender.bucket()
        );
    }
    Ok(())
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
        let named_ours = name.to_str().is_some_and(|n| {
            [
                SNAPSHOT_PREFIX,
                TEMPFILE_PREFIX,
                INDEX_PREFIX,
                INDEX_TEMP_PREFIX,
            ]
            .iter()
            .any(|p| n.starts_with(p))
        });
        let kind = entry.file_type()?;
        let is_dir = kind.is_dir();
        if !named_ours || !(kind.is_file() || is_dir && is_check_dir(&entry)?) {
            bail!(
                "work_dir {} holds {:?}, which the backup job didn't make; give it a directory \
                 of its own",
                dir.display(),
                name
            );
        }
        ours.push((entry.path(), is_dir));
    }
    // Snapshots hold every secret in the control store: nobody else may even list them.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    for (path, is_dir) in ours {
        // Neither follows a link.
        let removed = if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        removed.with_context(|| format!("removing stale {}", path.display()))?;
    }
    Ok(())
}

/// Is `entry`, a directory, one that a download is checked in (`Sender::verify_stream`): a
/// tempfile's name, ours, nothing in it but regular files? A restart in mid-check leaves it, and
/// it mustn't fail the next start.
fn is_check_dir(entry: &std::fs::DirEntry) -> Result<bool> {
    let name = entry.file_name();
    let random = name.to_str().and_then(|n| n.strip_prefix(TEMPFILE_PREFIX));
    // As tempfile names them.
    let named =
        random.is_some_and(|r| r.len() == 6 && r.bytes().all(|b| b.is_ascii_alphanumeric()));
    if !named || entry.metadata()?.uid() != euid() {
        return Ok(false);
    }
    for inner in std::fs::read_dir(entry.path())? {
        if !inner?.file_type()?.is_file() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;

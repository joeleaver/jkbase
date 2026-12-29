//! The keeper's config and keys: its own files, never the server's. Every secret is held to
//! the rules of a private key file ([`jkbase_seal::read_private_file`]: ours alone, no
//! symlink), and the config must be one only we or root can change, since it turns deletion on.

use anyhow::{Context, Result, bail, ensure};
use jkbase_backup::names;
use jkbase_backup::report::ReportKey;
use jkbase_s3::{S3Client, S3Config};
use jkbase_seal::{Identity, read_private_file};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    endpoint: String,
    region: String,
    /// The nightly bucket.
    bucket: String,
    credentials_file: PathBuf,
    hourly: Option<Hourly>,
    /// The key records and copies are opened with (`new-key --kind keeper`).
    identity_file: PathBuf,
    /// The key reports are signed with (`new-key --kind signing`).
    signing_key_file: PathBuf,
    /// Notes, run lock and scratch: ours alone.
    #[serde(default = "state_dir")]
    state_dir: PathBuf,
    /// Where the server picks reports up.
    #[serde(default = "report_dir")]
    report_dir: PathBuf,
    /// The switch: until it is true nothing is deleted, while locks are still extended.
    #[serde(default)]
    deletion: bool,
    #[serde(default = "check_gib")]
    check_gib_per_day: u64,
    #[serde(default = "check_hours")]
    check_hours_per_day: u64,
    /// Left free on the state directory's disk: a copy that needs more isn't checked.
    #[serde(default = "keep_free")]
    keep_free_gib: u64,
    /// Where a check VM is asked for (`jkbase-keeper-check.socket`).
    #[serde(default = "check_socket")]
    check_socket: PathBuf,
    /// The check VM's memory. The unit that runs it allows a little more (docs/keeper.md).
    #[serde(default = "check_mem")]
    check_mem_mib: u32,
    /// Records and retire notes (`name@version`, as a report gives them) that a person has
    /// decided to give up: those that can't be opened, and copies that are damaged. Each may
    /// otherwise stop all deletion, as nobody knows what it names or why it is so.
    #[serde(default)]
    discard_records: BTreeSet<String>,
    /// Objects of no program of ours that the operator knows of (a locked test object): left
    /// alone as any such, but not a problem until their day.
    #[serde(default)]
    expected_names: Vec<Expected>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    /// The exact name: a pattern could hide what nobody has seen.
    name: String,
    /// `YYYY-MM-DD`, UTC, from which it is reported again. Required, so that nobody forgets it.
    until: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hourly {
    bucket: String,
    credentials_file: PathBuf,
    endpoint: Option<String>,
    region: Option<String>,
}

fn state_dir() -> PathBuf {
    "/var/lib/jkbase-keeper".into()
}
fn report_dir() -> PathBuf {
    "/var/lib/jkbase-keeper/reports".into()
}
fn check_gib() -> u64 {
    200
}
fn check_hours() -> u64 {
    6
}
fn keep_free() -> u64 {
    20
}
fn check_socket() -> PathBuf {
    "/run/jkbase-keeper-check.sock".into()
}
fn check_mem() -> u32 {
    2048
}

/// What a run needs, with every key loaded.
pub struct Setup {
    pub nightly: S3Client,
    pub hourly: Option<S3Client>,
    pub identity: Identity,
    pub signing: ReportKey,
    pub state_dir: PathBuf,
    pub report_dir: PathBuf,
    pub deletion: bool,
    pub check_bytes: u64,
    pub check_secs: u64,
    pub keep_free: u64,
    pub check_socket: PathBuf,
    pub check_mem_mib: u32,
    pub discard: BTreeSet<String>,
    /// Name to the moment it stops being expected.
    pub expected: BTreeMap<String, u64>,
}

/// Read the config at `path` and everything it names.
pub fn load(path: &Path) -> Result<Setup> {
    let text = read_config(path).with_context(|| format!("config {}", path.display()))?;
    // The error's own text quotes the config, which holds no secret.
    let f: File = toml::from_str(&text).with_context(|| format!("config {}", path.display()))?;
    resolve(f)
}

fn resolve(f: File) -> Result<Setup> {
    let client = |endpoint: &str, region: &str, bucket: &str, credentials: &Path| {
        let (access_key, secret_key) = key_pair(credentials)
            .with_context(|| format!("credentials file {}", credentials.display()))?;
        S3Client::new(S3Config {
            endpoint: endpoint.into(),
            region: region.into(),
            bucket: bucket.into(),
            access_key,
            secret_key: secret_key.to_string(),
            allow_http: false,
            forbid_host: None,
        })
        .with_context(|| format!("bucket {bucket}"))
    };
    let nightly = client(&f.endpoint, &f.region, &f.bucket, &f.credentials_file)?;
    let hourly = f
        .hourly
        .as_ref()
        .map(|h| {
            // One bucket under both rules would have its nightly copies deleted after 2 days.
            ensure!(
                h.bucket != f.bucket,
                "[hourly] must be another bucket than {}",
                f.bucket
            );
            client(
                h.endpoint.as_deref().unwrap_or(&f.endpoint),
                h.region.as_deref().unwrap_or(&f.region),
                &h.bucket,
                &h.credentials_file,
            )
        })
        .transpose()?;
    ensure!(
        f.check_gib_per_day > 0 && f.check_hours_per_day > 0,
        "check_gib_per_day and check_hours_per_day must be above 0"
    );
    ensure!(f.check_mem_mib >= 256, "check_mem_mib must be 256 or more");
    for d in &f.discard_records {
        ensure!(
            d.split_once('@').is_some_and(|(n, v)| {
                let sealed = [names::RECORDS, names::RETIRE_NOTES];
                let ours = n == names::CONTROL_STORE || sealed.iter().any(|p| n.starts_with(p));
                ours && !v.is_empty()
            }),
            "discard_records: {d:?} isn't r/<name>@<version>, t/<name>@<version> or {}@<version>",
            names::CONTROL_STORE
        );
    }
    let mut expected = BTreeMap::new();
    for Expected { name, until } in f.expected_names {
        ensure!(!name.is_empty(), "expected_names: an empty name");
        ensure!(
            !crate::scan::is_ours(&name),
            "expected_names: {name:?} is a name our own programs write"
        );
        let day = jkbase_s3::time::from_iso8601(&format!("{until}T00:00:00Z"));
        let day = day.with_context(|| {
            format!("expected_names: {name:?}: until = {until:?} isn't a day (YYYY-MM-DD)")
        })?;
        ensure!(
            expected.insert(name.clone(), day).is_none(),
            "expected_names: {name:?} is given twice"
        );
    }
    private_dir(&f.state_dir, 0o077)?;
    // The server reads reports; nobody else may add one's file or take it away.
    private_dir(&f.report_dir, 0o022)?;
    Ok(Setup {
        nightly,
        hourly,
        identity: Identity::load(&f.identity_file)
            .with_context(|| format!("identity_file {}", f.identity_file.display()))?,
        signing: ReportKey::load(&f.signing_key_file)
            .with_context(|| format!("signing_key_file {}", f.signing_key_file.display()))?,
        state_dir: f.state_dir,
        report_dir: f.report_dir,
        deletion: f.deletion,
        check_bytes: f.check_gib_per_day.saturating_mul(1 << 30),
        check_secs: hours(f.check_hours_per_day) * 3600,
        keep_free: f.keep_free_gib.saturating_mul(1 << 30),
        check_socket: f.check_socket,
        check_mem_mib: f.check_mem_mib,
        discard: f.discard_records,
        expected,
    })
}

/// With more, a run could outlast its unit's limit.
const MAX_HOURS: u64 = 16;

/// Lowered, not refused: that would stop the extending of locks too.
fn hours(asked: u64) -> u64 {
    if asked > MAX_HOURS {
        tracing::warn!(
            "check_hours_per_day = {asked} is too long for a daily run: {MAX_HOURS} is used"
        );
    }
    asked.min(MAX_HOURS)
}

/// The config, refused if anyone but its owner (us or root) could have written it.
fn read_config(path: &Path) -> Result<String> {
    use std::io::Read;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    ensure!(m.is_file(), "not a regular file");
    ensure!(
        may_own(m.uid(), euid()),
        "must belong to root or the keeper's user"
    );
    ensure!(
        m.mode() & 0o022 == 0,
        "mode {:04o} lets group or others change it",
        m.mode() & 0o7777
    );
    let mut text = String::new();
    f.take(1 << 20).read_to_string(&mut text)?;
    Ok(text)
}

/// Whether a config of `owner`'s may be believed by a keeper running as `us`.
fn may_own(owner: u32, us: u32) -> bool {
    owner == 0 || owner == us
}

/// `dir`, made if missing (0700, or 0750 if only `022` is refused), and refused if it is
/// somebody else's or has any of the mode bits in `refuse`.
fn private_dir(dir: &Path, refuse: u32) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mode = 0o750 & !refuse;
    if let Err(e) = std::fs::DirBuilder::new().mode(mode).create(dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e).with_context(|| format!("making {}", dir.display()));
    }
    let m = std::fs::symlink_metadata(dir).with_context(|| dir.display().to_string())?;
    if !m.is_dir() || m.uid() != euid() || m.permissions().mode() & refuse != 0 {
        bail!(
            "{} must be a directory of the keeper's own user, mode {mode:04o}",
            dir.display()
        );
    }
    Ok(())
}

pub fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// An env-style key pair, as the server's credentials files are written: the two lines, blank
/// lines and `#` comments, nothing else. Errors name the line, never its content.
fn key_pair(path: &Path) -> Result<(String, Zeroizing<String>)> {
    let text = read_private_file(path)?;
    let (mut id, mut secret) = (None, None);
    for (n, line) in text.lines().map(str::trim).enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (slot, value) = match line.split_once('=') {
            Some(("AWS_ACCESS_KEY_ID", v)) => (&mut id, v),
            Some(("AWS_SECRET_ACCESS_KEY", v)) => (&mut secret, v),
            _ => bail!(
                "line {}: expected AWS_ACCESS_KEY_ID= or AWS_SECRET_ACCESS_KEY=",
                n + 1
            ),
        };
        ensure!(slot.is_none(), "line {}: given twice", n + 1);
        ensure!(
            !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()),
            "line {}: empty or malformed value",
            n + 1
        );
        *slot = Some(Zeroizing::new(value.to_string()));
    }
    match (id, secret) {
        (Some(id), Some(secret)) => Ok((id.to_string(), secret)),
        _ => bail!("both AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY are required"),
    }
}

/// Held for a whole run, so two never act on one another's half-done work. Released by the
/// kernel when the process ends, however it ends.
pub struct RunLock {
    held: std::fs::File,
}

impl RunLock {
    pub fn take(state_dir: &Path) -> Result<Self> {
        use std::os::fd::AsRawFd;
        let path = state_dir.join("run.lock");
        crate::steps::step("take the lock")?;
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .with_context(|| path.display().to_string())?;
        // SAFETY: a valid descriptor that `f` keeps open; no memory is passed.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = std::io::Error::last_os_error();
            return Err(e).context("another keeper run is still going");
        }
        Ok(Self { held: f })
    }
}

impl Drop for RunLock {
    /// Closing the file isn't enough: a child being started by another thread holds a duplicate
    /// of it until it execs, and the lock with it.
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: a valid descriptor that `held` keeps open; no memory is passed.
        unsafe { libc::flock(self.held.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;

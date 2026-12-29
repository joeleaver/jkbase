//! The server's own secrets (DNS provider tokens, the operator's admin token), each given as the
//! path of a root-only file. systemd publishes every `Environment=` value to any local user
//! (`systemctl show`, whatever the drop-in's mode) and `ps` every argument; a path says nothing.
//!
//! A new secret needs only a `…_file` flag and [`read_secret`], as the mail DNS token has: the
//! value forms [`resolve`] still takes are for setups older than the files.
//!
//! The file must be a regular file (a symlink is refused, never followed), owned by root or this
//! server's user (no one else could have planted or edited it), and closed to everyone else (0600
//! or tighter), checked on the opened file itself so nothing can swap it between the check and
//! the read. Errors name the file or the setting, never what is in it.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use zeroize::Zeroizing;

/// A secret value: `Debug` never shows it, and there is no `Display`.
#[derive(Clone)]
pub(crate) struct Secret(Zeroizing<String>);

impl Secret {
    pub(crate) fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// For clap. Never fails, so no parse error can quote the value.
impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self::new(value.to_string())
    }
}

/// The secrets that came in the environment, taken out of it.
#[derive(Debug, Default)]
pub(crate) struct EnvSecrets(HashMap<&'static str, Secret>);

impl EnvSecrets {
    /// Take `names` out of the environment, so no child (jailer, build tools, `ip`) inherits a
    /// secret. MUST be called on the main thread BEFORE the tokio runtime or any other thread
    /// exists: `remove_var` races concurrent readers of the environment.
    pub(crate) fn take(names: &[&'static str]) -> Result<Self> {
        let mut found = HashMap::new();
        for name in names {
            let Some(value) = std::env::var_os(name) else {
                continue;
            };
            // SAFETY: single-threaded startup, as above.
            unsafe { std::env::remove_var(name) };
            // Not the error itself: it carries the value.
            let Ok(value) = value.into_string() else {
                bail!("{name} is not valid UTF-8");
            };
            found.insert(*name, Secret::new(value));
        }
        Ok(Self(found))
    }

    #[cfg(test)]
    pub(crate) fn of(vars: &[(&'static str, &str)]) -> Self {
        Self(vars.iter().map(|(k, v)| (*k, Secret::from(*v))).collect())
    }

    pub(crate) fn get(&self, name: &str) -> Option<Secret> {
        self.0.get(name).cloned()
    }
}

/// The one value of the secret `name` (its env name), given directly (flag or env) or as a file.
/// Both is an error: which one counts must never be a guess when a secret is being replaced. A
/// blank direct value is none: a blank admin token would match a blank header.
pub(crate) fn resolve(
    name: &str,
    direct: Option<Secret>,
    file: Option<&Path>,
) -> Result<Option<Secret>> {
    let direct = direct.filter(|s| !s.expose().trim().is_empty());
    match (direct, file) {
        (Some(_), Some(_)) => bail!("{name} and {name}_FILE are both set; keep only {name}_FILE"),
        (Some(value), None) => Ok(Some(value)),
        (None, Some(path)) => read_secret(path, &format!("{name}_FILE")).map(Some),
        (None, None) => Ok(None),
    }
}

/// The one-line secret in the file at `path`, without the newline an editor or `echo` leaves.
/// `what` names it in errors.
pub(crate) fn read_secret(path: &Path, what: &str) -> Result<Secret> {
    let text = read_private(path, what)?;
    let value = text.trim();
    if value.is_empty() {
        bail!("{what} {} is empty", path.display());
    }
    // A second line is a wrong file or a bad paste, and would only fail much later, in a header.
    if value.chars().any(char::is_control) {
        bail!(
            "{what} {} must hold one line and nothing else",
            path.display()
        );
    }
    Ok(Secret::from(value))
}

/// The text of the file at `path`, if only root or this server's user can have written it and no
/// one else can read it.
pub(crate) fn read_private(path: &Path, what: &str) -> Result<Zeroizing<String>> {
    // SAFETY: geteuid has no preconditions and can't fail.
    read_private_as(path, what, unsafe { libc::geteuid() })
}

fn read_private_as(path: &Path, what: &str, euid: u32) -> Result<Zeroizing<String>> {
    let ctx = || format!("reading {what} {}", path.display());
    // O_NONBLOCK: opening a FIFO must not hang the boot.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("{} (a symlink is refused)", ctx()))?;
    let meta = file.metadata().with_context(ctx)?;
    if !meta.file_type().is_file() {
        bail!("{what} {} is not a regular file", path.display());
    }
    if !owner_trusted(meta.uid(), euid) {
        bail!(
            "{what} {} must be owned by root or this server's user",
            path.display()
        );
    }
    if meta.mode() & 0o077 != 0 {
        bail!(
            "{what} {} is open to group or other; chmod 0600 it",
            path.display()
        );
    }
    let mut text = Zeroizing::new(String::new());
    file.read_to_string(&mut text).with_context(ctx)?;
    Ok(text)
}

/// Only root or the server itself may own the file: anyone else who owns it can rewrite it.
fn owner_trusted(owner: u32, euid: u32) -> bool {
    owner == 0 || owner == euid
}

#[cfg(test)]
#[path = "secret_file_tests.rs"]
mod tests;

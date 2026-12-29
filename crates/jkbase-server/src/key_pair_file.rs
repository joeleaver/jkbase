//! An S3-style access key pair from a root-only drop-in (never a flag, so it never shows in `ps`
//! or a unit file). Env-file lines `AWS_ACCESS_KEY_ID=…` and `AWS_SECRET_ACCESS_KEY=…`, each
//! exactly once; blank lines and `#` comments allowed, anything else refused. The file must be
//! a regular file (a symlink is refused, never followed), owned by root or this server's user
//! (no one else could have planted or edited it), and readable by no one else (0600 or tighter), checked on the opened file itself so nothing
//! can swap it between the check and the read. Errors name the file and the line number,
//! never a line's content.
//! Used for SES (managed mail) and the off-host backup bucket; [`read_secret`], with the same rules
//! for the file, for the CDN provider's key.

use anyhow::{Context, Result, bail};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use zeroize::Zeroizing;

pub(crate) struct KeyPair {
    pub(crate) access_key_id: String,
    pub(crate) secret_access_key: Zeroizing<String>,
}

impl std::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyPair")
            .field("access_key_id", &self.access_key_id)
            .finish_non_exhaustive()
    }
}

/// Read the key pair at `path`; `what` names it in errors ("SES", "backup S3").
pub(crate) fn read_key_pair(path: &Path, what: &str) -> Result<KeyPair> {
    let what = format!("{what} credentials file");
    let text = read_private(path, &what)?;
    parse(&text).with_context(|| format!("{what} {}", path.display()))
}

/// The one-line secret in the file at `path`, without the newline an editor or `echo` leaves.
/// `what` names it in errors.
pub(crate) fn read_secret(path: &Path, what: &str) -> Result<Zeroizing<String>> {
    let text = read_private(path, what)?;
    let value = text.trim();
    if value.is_empty() {
        bail!("{what} {} is empty", path.display());
    }
    if value.chars().any(char::is_control) {
        bail!("{what} {} must hold one line and nothing else", path.display());
    }
    Ok(Zeroizing::new(value.to_string()))
}

/// The text of the file at `path`, if it is as this module's rules want it.
fn read_private(path: &Path, what: &str) -> Result<Zeroizing<String>> {
    let ctx = || format!("reading {what} {}", path.display());
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("{} (a symlink is refused)", ctx()))?;
    let meta = file.metadata().with_context(ctx)?;
    if !meta.file_type().is_file() {
        bail!(
            "{what} {} is not a regular file",
            path.display()
        );
    }
    // SAFETY: geteuid has no preconditions and can't fail.
    if !owner_trusted(meta.uid(), unsafe { libc::geteuid() }) {
        bail!(
            "{what} {} must be owned by root or this server's user",
            path.display()
        );
    }
    if meta.mode() & 0o077 != 0 {
        bail!(
            "{what} {} is readable by group or other; chmod 0600 it",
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

pub(crate) fn parse(text: &str) -> Result<KeyPair> {
    let (mut id, mut secret) = (None, None);
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (dst, value) = match line.split_once('=') {
            Some(("AWS_ACCESS_KEY_ID", v)) => (&mut id, v),
            Some(("AWS_SECRET_ACCESS_KEY", v)) => (&mut secret, v),
            _ => bail!(
                "line {}: expected AWS_ACCESS_KEY_ID= or AWS_SECRET_ACCESS_KEY=",
                n + 1
            ),
        };
        if dst.is_some() {
            bail!("line {}: key given twice", n + 1);
        }
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic()) {
            bail!("line {}: empty or malformed value", n + 1);
        }
        *dst = Some(value.to_string());
    }
    match (id, secret) {
        (Some(access_key_id), Some(secret)) => Ok(KeyPair {
            access_key_id,
            secret_access_key: Zeroizing::new(secret),
        }),
        _ => bail!("both AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY are required"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    pub(crate) const GOOD: &str = "# control user\nAWS_ACCESS_KEY_ID=AKIAEXAMPLE\n\nAWS_SECRET_ACCESS_KEY=s3cr3t/Example+key\n";

    #[test]
    fn parses_the_env_file_and_refuses_anything_else() {
        let c = parse(GOOD).unwrap();
        assert_eq!(c.access_key_id, "AKIAEXAMPLE");
        assert_eq!(c.secret_access_key.as_str(), "s3cr3t/Example+key");
        for bad in [
            "",
            "AWS_ACCESS_KEY_ID=a\n",
            "AWS_ACCESS_KEY_ID=a\nAWS_ACCESS_KEY_ID=b\nAWS_SECRET_ACCESS_KEY=c\n",
            "AWS_ACCESS_KEY_ID=a\nAWS_SECRET_ACCESS_KEY=\n",
            "AWS_ACCESS_KEY_ID=a\nAWS_SECRET_ACCESS_KEY=c\nAWS_SESSION_TOKEN=t\n",
            "export AWS_ACCESS_KEY_ID=a\nAWS_SECRET_ACCESS_KEY=c\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn errors_and_debug_never_echo_the_secret() {
        let err = format!(
            "{:#}",
            parse("AWS_SECRET_ACCESS_KEY=hunter2 x\n").unwrap_err()
        );
        assert!(!err.contains("hunter2"), "{err}");
        let dbg = format!("{:?}", parse(GOOD).unwrap());
        assert!(!dbg.contains("s3cr3t"), "{dbg}");
    }

    #[test]
    fn refuses_a_group_readable_or_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("creds");
        assert!(read_key_pair(&path, "test").is_err());
        std::fs::write(&path, GOOD).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_key_pair(&path, "test").is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_key_pair(&path, "test").is_ok());
    }

    /// A symlink is refused, even to a good file (it could be pointed anywhere), and so is
    /// anything but a regular file.
    #[test]
    fn refuses_a_symlink_or_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::write(&real, GOOD).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_key_pair(&real, "test").is_ok());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = format!("{:#}", read_key_pair(&link, "test").unwrap_err());
        assert!(err.contains("symlink"), "{err}");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(read_key_pair(&sub, "test").is_err());
    }

    #[test]
    fn only_root_or_the_server_may_own_it() {
        assert!(owner_trusted(0, 1000));
        assert!(owner_trusted(1000, 1000));
        assert!(owner_trusted(0, 0));
        assert!(!owner_trusted(1001, 1000));
        assert!(!owner_trusted(1000, 0));
    }
}

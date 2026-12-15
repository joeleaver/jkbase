//! The `jkbase-mail-control` access key, from a 0600 drop-in (never a flag, so it never shows in
//! `ps` or a unit file). Same format as jkbase-mail's `--ses-credentials-file`: env-file lines
//! `AWS_ACCESS_KEY_ID=…` and `AWS_SECRET_ACCESS_KEY=…`, each exactly once; blank lines and `#`
//! comments allowed, anything else refused. Errors name the line number, never its content.

use anyhow::{Context, Result, bail};
use aws_credential_types::Credentials;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub(crate) fn read_credentials(path: &Path) -> Result<Credentials> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("reading SES credentials file {}", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        bail!(
            "SES credentials file {} is readable by group or other; chmod 0600 it",
            path.display()
        );
    }
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading SES credentials file {}", path.display()))?;
    parse(&text).with_context(|| format!("SES credentials file {}", path.display()))
}

fn parse(text: &str) -> Result<Credentials> {
    let (mut id, mut secret) = (None, None);
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let slot = match line.split_once('=') {
            Some(("AWS_ACCESS_KEY_ID", v)) => (&mut id, v),
            Some(("AWS_SECRET_ACCESS_KEY", v)) => (&mut secret, v),
            _ => bail!(
                "line {}: expected AWS_ACCESS_KEY_ID= or AWS_SECRET_ACCESS_KEY=",
                n + 1
            ),
        };
        let (dst, value) = slot;
        if dst.is_some() {
            bail!("line {}: key given twice", n + 1);
        }
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic()) {
            bail!("line {}: empty or malformed value", n + 1);
        }
        *dst = Some(value.to_string());
    }
    match (id, secret) {
        (Some(id), Some(secret)) => Ok(Credentials::new(
            id,
            secret,
            None,
            None,
            "jkbase-mail-control",
        )),
        _ => bail!("both AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY are required"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "# control user\nAWS_ACCESS_KEY_ID=AKIAEXAMPLE\n\nAWS_SECRET_ACCESS_KEY=s3cr3t/Example+key\n";

    #[test]
    fn parses_the_env_file_and_refuses_anything_else() {
        let c = parse(GOOD).unwrap();
        assert_eq!(c.access_key_id(), "AKIAEXAMPLE");
        assert_eq!(c.secret_access_key(), "s3cr3t/Example+key");
        for bad in [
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
    fn errors_never_echo_the_secret() {
        let err = format!(
            "{:#}",
            parse("AWS_SECRET_ACCESS_KEY=hunter2 x\n").unwrap_err()
        );
        assert!(!err.contains("hunter2"), "{err}");
    }

    #[test]
    fn refuses_a_group_readable_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ses");
        std::fs::write(&path, GOOD).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_credentials(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_credentials(&path).is_ok());
    }
}

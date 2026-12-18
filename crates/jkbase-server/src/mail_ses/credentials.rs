//! The `jkbase-mail-control` access key, from a 0600 drop-in (never a flag, so it never shows in
//! `ps` or a unit file). Same format as jkbase-mail's `--ses-credentials-file`; read by
//! [`crate::key_pair_file`].

use anyhow::Result;
use aws_credential_types::Credentials;
use std::path::Path;

pub(crate) fn read_credentials(path: &Path) -> Result<Credentials> {
    let pair = crate::key_pair_file::read_key_pair(path, "SES")?;
    Ok(Credentials::new(
        pair.access_key_id,
        pair.secret_access_key.as_str(),
        None,
        None,
        "jkbase-mail-control",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn reads_the_drop_in_into_ses_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ses");
        std::fs::write(
            &path,
            "AWS_ACCESS_KEY_ID=AKIA\nAWS_SECRET_ACCESS_KEY=s/k+\n",
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_credentials(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let c = read_credentials(&path).unwrap();
        assert_eq!((c.access_key_id(), c.secret_access_key()), ("AKIA", "s/k+"));
    }
}

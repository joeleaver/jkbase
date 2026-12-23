//! Making the backup keys, and showing the public half of one. `new-key` and `public-key` need
//! no config, no network and no privileges: the recovery key is made on a person's own computer
//! and its private half never touches the server.
//!
//! A key is written once, to a new file only its owner can read; it is never printed. What is
//! printed is the line the server's or keeper's config wants.

use anyhow::{Context, Result};
use jkbase_backup::report::ReportKey;
use jkbase_seal::{HostKey, Identity, write_new};
use std::io::Write;
use std::path::Path;
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum KeyKind {
    /// The server's: wraps every project's data key (`host_key_file`).
    Host,
    /// The keeper's: opens copy records and copies (`identity_file`).
    Keeper,
    /// The offline one that opens every backup when all else is lost.
    Recovery,
    /// The keeper's: signs its reports (`signing_key_file`).
    Signing,
}

/// What the configs call the public half of each kind.
fn public_line(kind: KeyKind, public: &str) -> String {
    let setting = match kind {
        KeyKind::Host => return NO_PUBLIC.into(),
        KeyKind::Keeper => "keeper_recipient",
        KeyKind::Recovery => "recovery_recipient",
        KeyKind::Signing => "keeper_report_key",
    };
    format!("{setting} = \"{public}\"")
}

/// How the file of a keeper or recovery key begins.
fn title(kind: KeyKind) -> &'static str {
    match kind {
        KeyKind::Keeper => "# jkbase keeper key.",
        _ => "# jkbase recovery key.",
    }
}

const NO_PUBLIC: &str = "a host key has no public half: nothing to put in a config but its path";

/// Make a key of `kind` at `out` (0600, never over an existing file, on disk before this
/// returns) and return the line to show: its public half.
pub fn new_key(kind: KeyKind, out: &Path) -> Result<String> {
    let (secret, public): (Zeroizing<String>, String) = match kind {
        KeyKind::Host => (HostKey::generate().to_secret_line(), String::new()),
        KeyKind::Keeper | KeyKind::Recovery => {
            let id = Identity::generate();
            let public = id.to_public().to_string();
            // The age form allows comments: a file found years later says what it is.
            let mut text =
                Zeroizing::new(format!("{} Its public half is\n# {public}\n", title(kind)));
            let secret = id.to_secret_string();
            // Grown once, up front: a reallocation would leave the secret in freed memory.
            text.reserve_exact(secret.len() + 1);
            text.push_str(&secret);
            text.push('\n');
            (text, public)
        }
        KeyKind::Signing => {
            let key = ReportKey::generate();
            (key.to_secret_line(), key.verifier().to_string())
        }
    };
    write_new(out, 0o600, |w| Ok(w.write_all(secret.as_bytes())?))
        .with_context(|| format!("writing the new key {}", out.display()))?;
    // Read back as the programs that use it will: a key found unreadable later is lost.
    let line = public_key(kind, out)?;
    anyhow::ensure!(
        line == public_line(kind, &public),
        "{} doesn't read back as it was written; don't use it",
        out.display()
    );
    Ok(line)
}

/// The public half of the key file at `path`, as [`new_key`] showed it.
pub fn public_key(kind: KeyKind, path: &Path) -> Result<String> {
    let ctx = || format!("key file {}", path.display());
    let public = match kind {
        KeyKind::Host => {
            HostKey::load(path).with_context(ctx)?;
            String::new()
        }
        KeyKind::Keeper | KeyKind::Recovery => {
            let id = Identity::load(path).with_context(ctx)?;
            // Both are the same sort of key; what its file says it is, is all that tells them
            // apart. One mixed up would put the recovery key's other half in the wrong place.
            let other = match kind {
                KeyKind::Keeper => KeyKind::Recovery,
                _ => KeyKind::Keeper,
            };
            let text = jkbase_seal::read_private_file(path).with_context(ctx)?;
            let says = title(other);
            anyhow::ensure!(
                !text.lines().any(|l| l.starts_with(says)),
                "key file {} says it is another kind of key: \"{says}\"",
                path.display()
            );
            id.to_public().to_string()
        }
        KeyKind::Signing => ReportKey::load(path)
            .with_context(ctx)?
            .verifier()
            .to_string(),
    };
    Ok(public_line(kind, &public))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_new_key_reads_back_and_is_never_overwritten_or_shown() {
        let dir = tempfile::tempdir().unwrap();
        for (kind, setting) in [
            (KeyKind::Host, "a host key has no public half"),
            (KeyKind::Keeper, "keeper_recipient = \"age1pq1"),
            (KeyKind::Recovery, "recovery_recipient = \"age1pq1"),
            (KeyKind::Signing, "keeper_report_key = \""),
        ] {
            let p = dir.path().join(format!("{kind:?}"));
            let line = new_key(kind, &p).unwrap();
            assert!(line.starts_with(setting), "{line}");
            assert_eq!(public_key(kind, &p).unwrap(), line);
            let mode = std::fs::metadata(&p).unwrap().permissions().mode();
            assert_eq!(mode & 0o7777, 0o600);
            let text = std::fs::read_to_string(&p).unwrap();
            let secret = text.lines().last().unwrap();
            assert!(secret.len() >= 44 && !line.contains(secret));
            assert!(new_key(kind, &p).is_err(), "an existing key was replaced");
            assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(public_key(kind, &p).is_err());
        }
        // The shown halves are what the configs parse.
        let p = dir.path().join("again");
        let line = new_key(KeyKind::Recovery, &p).unwrap();
        let public = line.split('"').nth(1).unwrap();
        let recipient: jkbase_seal::Recipient = public.parse().unwrap();
        let sealed = jkbase_seal::envelope::seal(&[&recipient], b"x").unwrap();
        let id = Identity::load(&p).unwrap();
        assert_eq!(&**jkbase_seal::envelope::open(&id, &sealed).unwrap(), b"x");
    }

    #[test]
    fn a_key_of_another_kind_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (host, rec) = (dir.path().join("h"), dir.path().join("r"));
        new_key(KeyKind::Host, &host).unwrap();
        new_key(KeyKind::Recovery, &rec).unwrap();
        assert!(public_key(KeyKind::Recovery, &host).is_err());
        assert!(public_key(KeyKind::Host, &rec).is_err());
        assert!(public_key(KeyKind::Signing, &rec).is_err());
        // The same sort of key, told apart by what the file says; one that says nothing passes.
        let keeper = dir.path().join("k");
        new_key(KeyKind::Keeper, &keeper).unwrap();
        assert!(public_key(KeyKind::Keeper, &rec).is_err());
        assert!(public_key(KeyKind::Recovery, &keeper).is_err());
        let text = std::fs::read_to_string(&rec).unwrap();
        std::fs::write(&rec, text.lines().last().unwrap()).unwrap();
        public_key(KeyKind::Keeper, &rec).unwrap();
    }
}

//! age envelopes (<https://age-encryption.org/v1>) for what must be readable without the
//! host: copy records, retire notes, the control-store backup, and the recovery wrapping of
//! data keys. Each is encrypted to public keys only — the keeper's and the recovery key's —
//! so the server can write them but, holding neither private half, can't read them back.
//!
//! An envelope is **confidential, not authenticated to a sender**: anyone with the public
//! keys can make one. That is by design (the server must be able to), and why the keeper
//! trusts a record's claims only as far as "What the keeper trusts" in the design allows.
//!
//! Recovery and keeper keys are age's post-quantum hybrid keys (ML-KEM-768 + X25519), not
//! classic X25519: backups and the wrapped keys in them are kept for years, so "store now,
//! decrypt later" matters. The stock `age` CLI (v1.3+) opens any envelope during a hand
//! restore: `age -d -i recovery.key record.age`.

use crate::{Result, SealError};
use age::secrecy::ExposeSecret;
use std::fmt;
use std::io::{Read, Write};
use std::path::Path;
use std::str::FromStr;
use zeroize::Zeroizing;

/// A public key envelopes are encrypted to (`age1pq1…`). Not secret.
#[derive(Clone)]
pub struct Recipient(age::pq::Recipient);

impl FromStr for Recipient {
    type Err = SealError;
    fn from_str(s: &str) -> Result<Self> {
        age::pq::Recipient::from_str(s.trim())
            .map(Self)
            .map_err(|e| SealError::Malformed(format!("not an age post-quantum public key: {e}")))
    }
}

impl fmt::Display for Recipient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for Recipient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Recipient({})", self.0)
    }
}

/// A private key (`AGE-SECRET-KEY-PQ-1…`). The recovery identity is never on the server; the
/// keeper's lives only in the keeper's own key file.
pub struct Identity(age::pq::Identity);

impl Identity {
    pub fn generate() -> Self {
        Self(age::pq::Identity::generate())
    }
    pub fn to_public(&self) -> Recipient {
        Recipient(self.0.to_public())
    }
    /// The secret in age's text form, for writing a key file once. Zeroized on drop.
    pub fn to_secret_string(&self) -> Zeroizing<String> {
        Zeroizing::new(self.0.to_string().expose_secret().to_string())
    }
    /// Parse an age identity file: `#` comments and blank lines are skipped, and exactly one
    /// key must remain.
    pub fn from_file_text(text: &str) -> Result<Self> {
        let mut keys = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'));
        let (Some(line), None) = (keys.next(), keys.next()) else {
            return Err(SealError::Malformed(
                "identity file must hold exactly one key".into(),
            ));
        };
        age::pq::Identity::from_str(line)
            .map(Self)
            .map_err(|_| SealError::Malformed("not an age post-quantum secret key".into()))
    }
    /// [`Identity::from_file_text`] of a file that only its owner can read.
    pub fn load(path: &Path) -> Result<Self> {
        crate::keys::check_private_file(path)?;
        let text = Zeroizing::new(std::fs::read_to_string(path)?);
        Self::from_file_text(&text)
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Identity(<redacted>, public {})", self.0.to_public())
    }
}

fn encryptor(recipients: &[&Recipient]) -> Result<age::Encryptor> {
    if recipients.is_empty() {
        return Err(SealError::Malformed(
            "an envelope needs at least one recipient".into(),
        ));
    }
    age::Encryptor::with_recipients(recipients.iter().map(|r| &r.0 as &dyn age::Recipient))
        .map_err(|e| SealError::Malformed(format!("age: {e}")))
}

/// Encrypt a stream to every recipient (any one of them can open it).
pub fn seal_stream(recipients: &[&Recipient], mut src: impl Read, dst: impl Write) -> Result<()> {
    let mut w = encryptor(recipients)?.wrap_output(dst)?;
    std::io::copy(&mut src, &mut w)?;
    w.finish()?.flush()?;
    Ok(())
}

/// Decrypt a stream. As with [`crate::open`], output written before an error must be
/// discarded: the end is only authenticated at the end.
pub fn open_stream(identity: &Identity, src: impl Read, mut dst: impl Write) -> Result<()> {
    let d = age::Decryptor::new(std::io::BufReader::new(src)).map_err(map_decrypt)?;
    let mut r = d
        .decrypt(std::iter::once(&identity.0 as &dyn age::Identity))
        .map_err(map_decrypt)?;
    std::io::copy(&mut r, &mut dst).map_err(|e| match e.kind() {
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof => SealError::Auth,
        _ => SealError::Io(e),
    })?;
    dst.flush()?;
    Ok(())
}

fn map_decrypt(e: age::DecryptError) -> SealError {
    match e {
        age::DecryptError::Io(io) => SealError::Io(io),
        age::DecryptError::InvalidHeader | age::DecryptError::UnknownFormat => {
            SealError::Malformed(format!("not an age file: {e}"))
        }
        _ => SealError::Auth,
    }
}

/// Encrypt a small value in memory.
pub fn seal(recipients: &[&Recipient], plaintext: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    seal_stream(recipients, plaintext, &mut out)?;
    Ok(out)
}

/// Decrypt a small value in memory. The result is zeroized on drop.
pub fn open(identity: &Identity, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let mut out = Zeroizing::new(Vec::new());
    open_stream(identity, sealed, &mut *out)?;
    Ok(out)
}

/// Encrypt a file to a new file (`O_EXCL`; removed again on error).
pub fn seal_file(recipients: &[&Recipient], src: &Path, dst: &Path) -> Result<()> {
    let r = std::io::BufReader::new(std::fs::File::open(src)?);
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    let mut w = std::io::BufWriter::new(f);
    let done = seal_stream(recipients, r, &mut w)
        .and_then(|()| Ok(w.into_inner().map_err(|e| e.into_error())?.sync_all()?));
    if done.is_err() {
        let _ = std::fs::remove_file(dst);
    }
    done
}

/// Decrypt a file; the plaintext appears at `dst` only once the whole file has verified.
pub fn open_file(identity: &Identity, src: &Path, dst: &Path) -> Result<()> {
    let r = std::fs::File::open(src)?;
    let tmp = dst.with_file_name(format!(
        ".{}.opening-{}",
        dst.file_name().and_then(|n| n.to_str()).unwrap_or("out"),
        crate::ObjectId::random()
    ));
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let mut w = std::io::BufWriter::new(f);
    let done = open_stream(identity, r, &mut w).and_then(|()| {
        w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        Ok(std::fs::rename(&tmp, dst)?)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_recipient_opens_and_nobody_else_does() {
        let (keeper, recovery, stranger) = (
            Identity::generate(),
            Identity::generate(),
            Identity::generate(),
        );
        let env = seal(&[&keeper.to_public(), &recovery.to_public()], b"record").unwrap();
        assert_eq!(&*open(&keeper, &env).unwrap(), b"record");
        assert_eq!(&*open(&recovery, &env).unwrap(), b"record");
        assert!(matches!(open(&stranger, &env), Err(SealError::Auth)));
        let mut t = env.clone();
        let n = t.len();
        t[n - 5] ^= 1;
        assert!(matches!(open(&keeper, &t), Err(SealError::Auth)));
        assert!(open(&keeper, &env[..n - 1]).is_err());
        assert!(seal(&[], b"x").is_err());
    }

    #[test]
    fn keys_round_trip_through_text() {
        let id = Identity::generate();
        let text = format!("# created: test\n{}\n", id.to_secret_string().as_str());
        let back = Identity::from_file_text(&text).unwrap();
        assert_eq!(back.to_public().to_string(), id.to_public().to_string());
        let pubkey: Recipient = id.to_public().to_string().parse().unwrap();
        assert!(pubkey.to_string().starts_with("age1"));
        assert!(!format!("{id:?}").contains("AGE-SECRET-KEY"));
        let two = format!("{0}\n{0}\n", id.to_secret_string().as_str());
        assert!(Identity::from_file_text(&two).is_err());
    }

    #[test]
    fn large_files_stream_and_failed_open_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cs.redb");
        std::fs::write(&src, vec![3u8; 300_000]).unwrap();
        let id = Identity::generate();
        let env = dir.path().join("cs.age");
        seal_file(&[&id.to_public()], &src, &env).unwrap();
        let out = dir.path().join("restored");
        open_file(&id, &env, &out).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), std::fs::read(&src).unwrap());
        let other = dir.path().join("other");
        assert!(open_file(&Identity::generate(), &env, &other).is_err());
        assert!(!other.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }
}

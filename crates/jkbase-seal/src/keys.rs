//! Key material: the per-project [`DataKey`], the per-object [`ObjectId`] / [`ObjectKey`],
//! and the root-only [`HostKey`]. Secret types zeroize on drop and never print their bytes
//! (`Debug` is redacted), so a stray `{:?}` in a log can't leak one.

use crate::{Result, SealError};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hkdf::Hkdf;
use rand_core::{OsRng, RngCore};
use sha2::Sha256;
use std::fmt;
use std::io::Write;
use std::path::Path;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

/// Domain separation for object-key derivation. Changing it changes every derived key, so it
/// is part of the format version (`stream::VERSION`), never edited in place.
const OBJECT_KEY_SALT: &[u8] = b"jkbase-seal/v1/object-key";

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    OsRng.fill_bytes(&mut b);
    b
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex<const N: usize>(s: &str) -> Result<[u8; N]> {
    let bad = || SealError::Malformed(format!("expected {} lower-case hex chars", N * 2));
    // Only the canonical form `to_hex` writes: `from_str_radix` alone would also take `+f` and
    // upper case, so two different names could parse to one id (and one key).
    if s.len() != N * 2 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(bad());
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

/// Decode a base64 key straight into `out` (no stray copies; the decoded buffer is wiped).
fn decode_key(s: &str, out: &mut [u8; 32]) -> Result<()> {
    let v = Zeroizing::new(
        B64.decode(s.trim())
            .map_err(|_| SealError::Malformed("key is not base64".into()))?,
    );
    if v.len() != 32 {
        return Err(SealError::Malformed("key must be 32 bytes".into()));
    }
    out.copy_from_slice(&v);
    Ok(())
}

/// A random 128-bit name for one remote object. It is the object's remote name (so remote
/// names carry no project, database or customer name) and the HKDF input for its key.
/// Never reuse one: two objects under one id share a key *and* nonces.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId([u8; 16]);

impl ObjectId {
    pub fn random() -> Self {
        Self(random())
    }
    pub fn from_bytes(b: [u8; 16]) -> Self {
        Self(b)
    }
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
    /// Lower-case hex, 32 chars: the form used in remote names and records.
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }
    pub fn from_hex(s: &str) -> Result<Self> {
        unhex(s).map(Self)
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({})", self.to_hex())
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Identifies one generation of a project's [`DataKey`] (random, not derived from the key),
/// so a wrapped key can't be swapped for another generation's and a future rotation can tell
/// keys apart. Not secret, but it is never written next to anything that names the project
/// in remote storage.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct DataKeyId([u8; 16]);

impl DataKeyId {
    pub fn random() -> Self {
        Self(random())
    }
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }
    pub fn from_hex(s: &str) -> Result<Self> {
        unhex(s).map(Self)
    }
}

impl fmt::Debug for DataKeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DataKeyId({})", self.to_hex())
    }
}

/// A project's 256-bit data key. Every object key of the project derives from it.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct DataKey([u8; 32]);

impl DataKey {
    pub fn generate() -> Self {
        let mut k = Self([0; 32]);
        OsRng.fill_bytes(&mut k.0);
        k
    }
    #[cfg(test)]
    pub(crate) fn from_bytes(b: [u8; 32]) -> Self {
        Self(b)
    }
    /// Build from a 32-byte slice without an intermediate stack copy.
    pub(crate) fn from_slice(b: &[u8]) -> Self {
        let mut k = Self([0; 32]);
        k.0.copy_from_slice(b);
        k
    }
    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
    /// The key for one object: `HKDF-SHA256(salt = "jkbase-seal/v1/object-key", ikm = this
    /// key, info = id)`. Deterministic, so a ranged reader needs only the id it already has.
    pub fn object_key(&self, id: &ObjectId) -> ObjectKey {
        let hk = Hkdf::<Sha256>::new(Some(OBJECT_KEY_SALT), &self.0);
        let mut okm = [0u8; 32];
        hk.expand(id.as_bytes(), &mut okm)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        ObjectKey(okm)
    }
}

impl fmt::Debug for DataKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DataKey(<redacted>)")
    }
}

/// The key for one sealed object. Copy records carry these (inside an age envelope) so the
/// keeper and a hand restore can open exactly the files a record names.
#[derive(Clone, Zeroize, ZeroizeOnDrop, PartialEq, Eq)]
pub struct ObjectKey([u8; 32]);

impl ObjectKey {
    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
    /// Base64 of the raw key, for a copy record's (encrypted) body. Named loudly: the result
    /// is a secret and must only ever be written inside an [`envelope`](crate::envelope).
    pub fn to_secret_base64(&self) -> Zeroizing<String> {
        Zeroizing::new(B64.encode(self.0))
    }
    pub fn from_secret_base64(s: &str) -> Result<Self> {
        let mut k = Self([0; 32]);
        decode_key(s, &mut k.0)?;
        Ok(k)
    }
}

impl fmt::Debug for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ObjectKey(<redacted>)")
    }
}

/// The host's own 256-bit key, in a separate root-only file. It wraps each [`DataKey`] for
/// daily use. It dies with the host by design; the recovery wrapping is what survives.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct HostKey([u8; 32]);

impl HostKey {
    pub(crate) fn bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// A key that only lives in memory (tests, and tools that never persist one).
    pub fn generate() -> Self {
        let mut k = Self([0; 32]);
        OsRng.fill_bytes(&mut k.0);
        k
    }

    /// Create a new key file at `path`, mode 0400, fully on disk before it appears, and never
    /// over an existing file (replacing a host key would orphan every wrapped key). A crash
    /// mid-write leaves no file at `path`, so a retry starts clean. The parent must exist.
    pub fn create_file(path: &Path) -> Result<Self> {
        let key = Self::generate();
        let line = key.to_secret_line();
        crate::fsio::write_new(path, 0o400, |w| Ok(w.write_all(line.as_bytes())?))?;
        Ok(key)
    }

    /// The secret as [`HostKey::load`] reads it, for writing a key file once.
    pub fn to_secret_line(&self) -> Zeroizing<String> {
        let mut line = Zeroizing::new(B64.encode(self.0));
        line.push('\n');
        line
    }

    /// Load the key file, refusing one that anyone but its owner could read, a symlink, or
    /// a non-regular file ([`crate::fsio::read_private_file`]): a host key readable by another
    /// user would let that user unwrap every project's data key.
    pub fn load(path: &Path) -> Result<Self> {
        let text = crate::fsio::read_private_file(path)?;
        let mut k = Self([0; 32]);
        decode_key(&text, &mut k.0)?;
        Ok(k)
    }
}

impl fmt::Debug for HostKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HostKey(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn object_keys_differ_per_id_and_per_project() {
        let (a, b) = (DataKey::generate(), DataKey::generate());
        let (i, j) = (ObjectId::random(), ObjectId::random());
        assert!(
            a.object_key(&i) == a.object_key(&i),
            "derivation is deterministic"
        );
        assert!(a.object_key(&i) != a.object_key(&j));
        assert!(a.object_key(&i) != b.object_key(&i));
    }

    #[test]
    fn object_key_derivation_is_pinned() {
        // Pins HKDF salt/info layout: a silent change would make every backup unreadable.
        // Cross-checked against a hand-rolled RFC 5869 HKDF in Python.
        let k = DataKey::from_bytes([7u8; 32]);
        let id = ObjectId::from_bytes([9u8; 16]);
        assert_eq!(
            *k.object_key(&id).to_secret_base64(),
            "l96WivD9DuJbH3T7pQSelg/COktC9JIA/MqK6MNytf8="
        );
    }

    #[test]
    fn hex_round_trips_and_rejects_junk() {
        let id = ObjectId::random();
        assert_eq!(ObjectId::from_hex(&id.to_hex()).unwrap(), id);
        assert!(ObjectId::from_hex("zz").is_err());
        assert!(ObjectId::from_hex(&"g".repeat(32)).is_err());
        assert!(ObjectId::from_hex(&"é".repeat(16)).is_err());
        // Only the canonical form: no signs, no upper case.
        assert!(ObjectId::from_hex(&"+f".repeat(16)).is_err());
        assert!(ObjectId::from_hex(&"AB".repeat(16)).is_err());
    }

    #[test]
    fn debug_never_prints_secrets() {
        let k = DataKey::generate();
        assert_eq!(format!("{k:?}"), "DataKey(<redacted>)");
        let ok = k.object_key(&ObjectId::random());
        assert!(!format!("{ok:?}").contains(ok.to_secret_base64().as_str()));
    }

    #[test]
    fn host_key_file_is_created_0400_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("host.key");
        let k = HostKey::create_file(&p).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o400);
        assert_eq!(HostKey::load(&p).unwrap().0, k.0);
        assert!(
            HostKey::create_file(&p).is_err(),
            "never overwrites an existing key"
        );
    }

    #[test]
    fn host_key_refuses_group_readable_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("host.key");
        HostKey::create_file(&p).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o440)).unwrap();
        assert!(matches!(
            HostKey::load(&p),
            Err(SealError::UnsafeKeyFile { .. })
        ));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("link.key");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(matches!(
            HostKey::load(&link),
            Err(SealError::UnsafeKeyFile { .. })
        ));
        assert!(HostKey::load(&p).is_ok());
    }
}

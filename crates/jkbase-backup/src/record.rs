//! Copy records and retire notes: the only things the server tells the keeper (design, "What
//! the keeper trusts"). Both are age envelopes to the keeper's key **and** the recovery key,
//! so a hand restore needs nothing but the recovery key and a bucket listing.
//!
//! A record names an item by its random [`ItemId`] and its kind, and each file by exact remote
//! name *and version id*, sealed size and SHA-256, plus the one key that opens that file. It
//! never holds a project, database or customer name, nor a project's data key: a leaked record
//! opens only the files it lists.
//!
//! **The server can write lies here** (any holder of the public keys can). So the keeper
//! believes a record only as far as it can check it: every file must exist at that exact
//! version with that size and hash, and must open with the key given. A record that fails is
//! a bad copy, never a reason to delete anything.

use crate::{Error, ItemId, Result};
use jkbase_seal::{Encoding, Identity, ObjectId, ObjectKey, Recipient, envelope};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use zeroize::Zeroizing;

const FORMAT: u32 = 1;
/// No legitimate record or note is anywhere near this; the keeper refuses bigger envelopes
/// before decrypting so a hostile writer can't make it allocate without bound.
pub const MAX_ENVELOPE: u64 = 256 << 20;
/// More files than any copy names (a large index names segments, ~millions at most).
const MAX_FILES: usize = 20_000_000;

/// What an item is. Decides how the keeper checks a copy and how often.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ItemKind {
    /// A managed database: one file, the database's backup tar.
    Database,
    /// A project's mail: its tree snapshot plus the message bodies it names.
    Mail,
    /// A tenant data disk snapshot.
    Disk,
    /// A project's ordinary files: its object index plus the segments it names.
    Files,
}

/// What one file is within its copy (e.g. the index vs. the segments it names).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FileRole {
    /// The copy's main file: the database tar, the mail tree, the disk image, the index.
    Main,
    /// A file the main one names: a segment or a message body. Sent once, named by many copies.
    Part,
}

/// One remote file, exactly: an object version, and how to open it. Three layers, each
/// checked: the sealed bytes (`sealed_*`, checkable without the key), the bytes inside the
/// seal (`inner_size`), and the data they decode to (`data_*`, which bounds decompression:
/// a hostile record can't make a fetch write more than it names).
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRef {
    /// The file's random id; its remote name is [`crate::names::object`] of it, and it is the
    /// HKDF input of its key.
    #[serde(with = "crate::serde_hex::object_id")]
    pub id: ObjectId,
    /// The exact provider version. A second upload under the same name changes nothing here.
    pub version_id: String,
    pub role: FileRole,
    pub sealed_size: u64,
    /// SHA-256 of the sealed bytes, hex: checkable without the key.
    pub sealed_sha256: String,
    /// Bytes inside the seal (for `Zstd`, the compressed size): exactly what `sealed_size`
    /// implies, stored so a reader needn't recompute it.
    pub inner_size: u64,
    #[serde(with = "crate::serde_hex::encoding")]
    pub encoding: Encoding,
    /// The file's own bytes once opened and decoded: a fetch writes no more than this, and
    /// must end at exactly this with this SHA-256 (hex).
    pub data_size: u64,
    pub data_sha256: String,
    /// The key for this file only. Secret: only ever inside an envelope.
    #[serde(with = "crate::serde_hex::object_key")]
    pub key: ObjectKey,
}

impl std::fmt::Debug for FileRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileRef")
            .field("id", &self.id)
            .field("version_id", &self.version_id)
            .field("role", &self.role)
            .field("sealed_size", &self.sealed_size)
            .finish_non_exhaustive()
    }
}

/// One copy of one item: the files that make it up. A copy without a record doesn't exist.
/// Unknown fields are refused, so one envelope can't read as both a record and a note.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyRecord {
    pub format: u32,
    pub item: ItemId,
    pub kind: ItemKind,
    /// When the server took the copy (its claim; the keeper trusts the provider's upload time).
    pub taken_unix: u64,
    pub files: Vec<FileRef>,
}

/// "This item was deleted": the only thing that ends a copy's keeping early. Missing copies
/// never mean deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetireNote {
    pub format: u32,
    pub item: ItemId,
    pub retired_unix: u64,
}

impl CopyRecord {
    pub fn new(item: ItemId, kind: ItemKind, taken_unix: u64, files: Vec<FileRef>) -> Self {
        Self {
            format: FORMAT,
            item,
            kind,
            taken_unix,
            files,
        }
    }

    /// The record's `Main` file (every validated record has exactly one).
    pub fn main(&self) -> Option<&FileRef> {
        self.files.iter().find(|f| f.role == FileRole::Main)
    }

    /// Refuse a record no honest server writes: wrong format, no files, not exactly one main
    /// file, parts on a kind that has none, a file named twice, a version id that isn't
    /// plain printable ASCII (or is "null"), malformed hashes, or sizes that disagree.
    pub fn validate(&self) -> Result<()> {
        let bad = |m: &str| Err(Error::BadRecord(m.into()));
        if self.format != FORMAT {
            return bad("unknown record format");
        }
        if self.files.is_empty() || self.files.len() > MAX_FILES {
            return bad("record names no files, or too many");
        }
        if self
            .files
            .iter()
            .filter(|f| f.role == FileRole::Main)
            .count()
            != 1
        {
            return bad("record must have exactly one main file");
        }
        // A database or disk copy is one file; only indexes and mail trees name parts.
        if matches!(self.kind, ItemKind::Database | ItemKind::Disk) && self.files.len() != 1 {
            return bad("this kind of copy is a single file");
        }
        let mut seen = HashSet::with_capacity(self.files.len());
        for f in &self.files {
            if !seen.insert(f.id) {
                return bad("a file is named twice");
            }
            if f.version_id.is_empty()
                || f.version_id == "null"
                || f.version_id.len() > 1024
                || !f.version_id.bytes().all(|b| b.is_ascii_graphic())
            {
                return bad("bad version id");
            }
            if !is_sha256_hex(&f.sealed_sha256) || !is_sha256_hex(&f.data_sha256) {
                return bad("bad sha256");
            }
            if jkbase_seal::plain_len(f.sealed_size).ok() != Some(f.inner_size) {
                return bad("sealed and inner sizes disagree");
            }
            if f.encoding == Encoding::None && f.data_size != f.inner_size {
                return bad("an uncompressed file's data size must equal its inner size");
            }
        }
        Ok(())
    }
}

impl RetireNote {
    pub fn new(item: ItemId, retired_unix: u64) -> Self {
        Self {
            format: FORMAT,
            item,
            retired_unix,
        }
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn seal_json<T: Serialize>(recipients: &[&Recipient], v: &T) -> Result<Vec<u8>> {
    let json = Zeroizing::new(serde_json::to_vec(v).map_err(|e| Error::BadRecord(e.to_string()))?);
    Ok(envelope::seal(recipients, &json)?)
}

fn open_json<T: for<'de> Deserialize<'de>>(identity: &Identity, sealed: &[u8]) -> Result<T> {
    if sealed.len() as u64 > MAX_ENVELOPE {
        return Err(Error::BadRecord("envelope too large".into()));
    }
    let json = envelope::open(identity, sealed)?;
    serde_json::from_slice(&json).map_err(|e| Error::BadRecord(e.to_string()))
}

/// Seal a record to the keeper and the recovery key. Refuses an invalid one.
pub fn seal_record(recipients: &[&Recipient], r: &CopyRecord) -> Result<Vec<u8>> {
    r.validate()?;
    seal_json(recipients, r)
}

/// Open and validate a record.
pub fn open_record(identity: &Identity, sealed: &[u8]) -> Result<CopyRecord> {
    let r: CopyRecord = open_json(identity, sealed)?;
    r.validate()?;
    Ok(r)
}

pub fn seal_retire_note(recipients: &[&Recipient], n: &RetireNote) -> Result<Vec<u8>> {
    if n.format != FORMAT {
        return Err(Error::BadRecord("unknown retire-note format".into()));
    }
    seal_json(recipients, n)
}

pub fn open_retire_note(identity: &Identity, sealed: &[u8]) -> Result<RetireNote> {
    let n: RetireNote = open_json(identity, sealed)?;
    if n.format != FORMAT {
        return Err(Error::BadRecord("unknown retire-note format".into()));
    }
    Ok(n)
}

//! Copy records and retire notes: the only things the server tells the keeper (design, "What
//! the keeper trusts"). Both are age envelopes to the keeper's key **and** the recovery key,
//! so a hand restore needs nothing but the recovery key and a bucket listing.
//!
//! A record names an item by its random [`ItemId`] and its kind, and each file by exact remote
//! name *and version id*, sealed size and SHA-256, plus the one key that opens that file. It
//! never holds a project, database or customer name, nor a project's data key: a leaked record
//! opens only the files it lists. It says which items are one customer's ([`OwnerId`]), not whose.
//!
//! **The server can write lies here** (any holder of the public keys can). So the keeper
//! believes a record only as far as it can check it: every file must exist at that exact
//! version with that size and hash, and must open with the key given. A record that fails is
//! a bad copy, never a reason to delete anything.
//!
//! **A Files copy** (a project's object index) is a `Main` index file plus sealed
//! [`FileRole::PartList`]s ([`crate::part_list`]) naming its segments, so a million-object
//! index needs no million-entry record. What the keeper must check, inside its microVM, before
//! calling one good:
//!
//! - the record validates ([`CopyRecord::validate`]) and so does every part list
//!   ([`crate::part_list::open`]);
//! - an id repeated across the record and its lists is refused: each validates only on its
//!   own, so only the reader expanding them all can see it;
//! - every file, part lists and the parts they name, is present at its exact version, size
//!   and hash, and opens with its key;
//! - the index parses (engine layout 4 to 6);
//! - every local segment the index names maps, through its `segment_sent.file_id`, to a part
//!   in the lists with the same [`PartFacts`]; the record names no remote (slow-tier) segment;
//! - every segment and file id passes the engine's `check_id`.
//!
//! Mail copies may name part lists too (a tree with many message bodies): the keeper, and a
//! hand restore, must expand every [`FileRole::PartList`] a Files *or* Mail record names, and
//! check, extend and fetch the parts in it exactly as parts the record names itself, refusing
//! repeated ids the same way.
//!
//! Then it extends the locks on the record, its part lists and every part they name. **Hourly**
//! copies ([`CopySchedule::Hourly`]) are never checked and never extended: they live out their
//! short lock and go. An hourly record, its `Main` and its own part lists are in the hourly
//! bucket; the nightly part lists it names as they are, and every part, are in the nightly one,
//! as for every copy. Its verdicts, `(record, version, good|bad, checked_unix)`, are signed by
//! the keeper's signing key, whose public half is in the backup config: a forged "good" would
//! let the server free local segments. The server takes a verdict only for a nightly record in
//! its catalogue, of an item not retired, of the project's current generation; and it takes
//! the index seq it then marks backed up from its catalogue, never from the report.

use crate::{Error, ItemId, OwnerId, Result};
use jkbase_common::copy_check::PartFacts;
use jkbase_seal::{Encoding, Identity, ObjectId, ObjectKey, Recipient, envelope};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use zeroize::Zeroizing;

const FORMAT: u32 = 1;
/// The object-index layouts a Files copy may hold. A layout is added here before a server that
/// writes it ships: a copy the keeper calls bad for its layout alone would leave the item with no
/// good newer one.
pub const INDEX_LAYOUTS: std::ops::RangeInclusive<u64> = 4..=6;
/// No legitimate record or note is anywhere near this; the keeper refuses bigger envelopes
/// before decrypting so a hostile writer can't make it allocate without bound.
pub const MAX_ENVELOPE: u64 = 256 << 20;
/// More files than any copy names (a large index names segments, ~millions at most).
const MAX_FILES: usize = 20_000_000;
/// Longest provider version id accepted (OVH's are ~30 bytes; S3 allows far fewer than this).
pub(crate) const MAX_VERSION_ID: usize = 1024;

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
    /// A sealed list of parts ([`crate::part_list`]): how a copy names more parts than one
    /// record should hold. Immutable once sent, so many copies may name the same list.
    PartList,
}

/// How often a kind of copy is taken, which decides how the keeper treats it (module docs).
/// Absent in a record means nightly: records written before hourly copies existed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
/// Serialized as "nightly"/"hourly", as the control store's catalogue writes its own
/// schedule, so the two can become one type.
#[serde(rename_all = "lowercase")]
pub enum CopySchedule {
    /// Kept and checked by the keeper's rules.
    #[default]
    Nightly,
    /// A second, short-locked bucket; never checked, never extended. Only indexes are hourly
    /// by record (the hourly control store is a version of its fixed name, with no record).
    Hourly,
}

impl CopySchedule {
    fn is_nightly(&self) -> bool {
        *self == Self::Nightly
    }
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

impl FileRef {
    /// What a files index must say alike of this file (docs/keeper.md, "The check VM").
    pub fn facts(&self) -> PartFacts<'_> {
        // Every field is named: a new one is compared too, or left out here on purpose.
        let Self {
            id,
            version_id,
            role: _,
            sealed_size,
            sealed_sha256,
            inner_size,
            encoding,
            data_size,
            data_sha256,
            // Secret, and in no index.
            key: _,
        } = self;
        PartFacts {
            file_id: id.to_hex().into(),
            version_id,
            sealed_size: *sealed_size,
            sealed_sha256,
            inner_size: *inner_size,
            encoding: encoding_name(*encoding),
            data_size: *data_size,
            data_sha256,
        }
    }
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
    /// A Files copy's index sequence number: what the server marks backed up once the keeper
    /// calls the copy good, and what a restore bumps past. Only Files copies have one. Both
    /// new fields are left out when at their default, so a record of any other kind reads
    /// exactly as before to an older reader (which refuses unknown fields).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "CopySchedule::is_nightly")]
    pub schedule: CopySchedule,
    /// Whose item it is, if a tenant's: the keeper gives each owner one share of its time, and
    /// an item without one a share of its own. Left out if there is none, as above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<OwnerId>,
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
    /// A nightly copy of any kind but Files (see [`CopyRecord::new_files`]).
    pub fn new(item: ItemId, kind: ItemKind, taken_unix: u64, files: Vec<FileRef>) -> Self {
        Self {
            format: FORMAT,
            item,
            kind,
            taken_unix,
            index_seq: None,
            schedule: CopySchedule::Nightly,
            owner: None,
            files,
        }
    }

    pub fn owned_by(self, owner: Option<OwnerId>) -> Self {
        Self { owner, ..self }
    }

    /// A copy of a project's files: its index as `Main` at `index_seq`, plus its part lists.
    pub fn new_files(
        item: ItemId,
        index_seq: u64,
        schedule: CopySchedule,
        taken_unix: u64,
        files: Vec<FileRef>,
    ) -> Self {
        Self {
            index_seq: Some(index_seq),
            schedule,
            ..Self::new(item, ItemKind::Files, taken_unix, files)
        }
    }

    /// The record's `Main` file (every validated record has exactly one).
    pub fn main(&self) -> Option<&FileRef> {
        self.files.iter().find(|f| f.role == FileRole::Main)
    }

    /// Refuse a record no honest server writes: wrong format, no files, not exactly one main
    /// file, parts on a kind that has none, an index seq on anything but a Files copy (or a
    /// Files copy without one), an hourly copy that isn't Files, a file named twice, or a
    /// file that fails [`FileRef::validate`].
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
        let has_parts = matches!(self.kind, ItemKind::Files | ItemKind::Mail);
        if !has_parts && self.files.len() != 1 {
            return bad("this kind of copy is a single file");
        }
        if (self.kind == ItemKind::Files) != self.index_seq.is_some() {
            return bad("an index seq belongs to Files copies, and every one has it");
        }
        // The control store's hourly copies carry no record, so only indexes are hourly here.
        if self.schedule == CopySchedule::Hourly && self.kind != ItemKind::Files {
            return bad("only Files copies are hourly");
        }
        let mut seen = HashSet::with_capacity(self.files.len());
        for f in &self.files {
            if !seen.insert(f.id) {
                return bad("a file is named twice");
            }
            f.validate()?;
        }
        Ok(())
    }
}

impl FileRef {
    /// Refuse an entry no honest server writes: a version id that isn't plain printable ASCII
    /// (or is "null"), malformed hashes, or sizes that disagree. Shared by records and part
    /// lists, so a list entry is held to exactly a record's rules.
    pub fn validate(&self) -> Result<()> {
        let bad = |m: &str| Err(Error::BadRecord(m.into()));
        if self.version_id.is_empty()
            || self.version_id == "null"
            || self.version_id.len() > MAX_VERSION_ID
            || !self.version_id.bytes().all(|b| b.is_ascii_graphic())
        {
            return bad("bad version id");
        }
        if !is_sha256_hex(&self.sealed_sha256) || !is_sha256_hex(&self.data_sha256) {
            return bad("bad sha256");
        }
        if jkbase_seal::plain_len(self.sealed_size).ok() != Some(self.inner_size) {
            return bad("sealed and inner sizes disagree");
        }
        if self.encoding == Encoding::None && self.data_size != self.inner_size {
            return bad("an uncompressed file's data size must equal its inner size");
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
/// The name a record gives `e`: what a caller storing a [`FileRef`]'s facts in its own rows
/// writes, so the two can't disagree.
pub fn encoding_name(e: Encoding) -> &'static str {
    crate::serde_hex::encoding::name(e)
}

/// The encoding [`encoding_name`] gives that name, or `None`: how such a caller reads its
/// rows back into a [`FileRef`].
pub fn encoding_from_name(name: &str) -> Option<Encoding> {
    [Encoding::None, Encoding::Zstd]
        .into_iter()
        .find(|e| encoding_name(*e) == name)
}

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

#[cfg(test)]
#[path = "record_tests.rs"]
mod tests;

//! The off-host backup of local files as the engine sees it: the versions waiting to go,
//! the sender's journal, and the outbox of sent files nothing names any more. The engine
//! uploads nothing itself; the server's sender does, and records each step here. See
//! `index::backup` for the state and why each step is crash-safe.

use crate::index::SegRef;
use crate::store::ObjectMeta;
use serde::{Deserialize, Serialize};

/// A live version waiting to go off-host, as [`next_backup_batch`] hands it out. Pass it
/// back whole to every later step: it names the version the files are sent for, and
/// [`mark_sent`] names exactly it, even once a newer version has replaced it.
///
/// [`next_backup_batch`]: crate::ObjectStore::next_backup_batch
/// [`mark_sent`]: crate::ObjectStore::mark_sent
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupJob {
    pub bucket: String,
    pub key: String,
    /// The `backup.change_seq` number of the change that made this version live.
    pub change: u64,
    pub meta: ObjectMeta,
    /// The whole manifest, every segment local.
    pub segments: Vec<SegRef>,
    /// Segments already off-host for this version (a send cut short by a restart or a
    /// failure): the sender skips them.
    pub uploaded: Vec<String>,
}

/// One sent file, in the sender's format's terms. Plain fields, so the engine needn't
/// link the backup crate (seal, S3 client) for rows it only stores, and so it never holds
/// a file's key: the sender derives that from `file_id`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SentSegment {
    /// The file's random id at the backup bucket (hex), never the segment id.
    pub file_id: String,
    /// The exact provider version the upload minted.
    pub version_id: String,
    pub sealed_size: u64,
    /// SHA-256 of the sealed bytes, hex.
    pub sealed_sha256: String,
    /// Bytes inside the seal.
    pub inner_size: u64,
    /// The seal's encoding, by the format's name for it.
    pub encoding: String,
    /// The file's bytes once opened: the segment's own size.
    pub data_size: u64,
    pub data_sha256: String,
    /// The sealed part list that lists the file, once an index copy has put it in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<String>,
}

/// An upload begun and not finished: after a restart the server asks the provider whether
/// `file_id` arrived, then finishes or abandons it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSend {
    pub segment: String,
    pub file_id: String,
    /// Unix secs the send began.
    pub since: u64,
    pub bucket: String,
    pub key: String,
    /// The version it was sent for ([`BackupJob::change`]).
    pub change: u64,
}

/// A sent file no index copy will name again, for the ledger: its bytes stay at the
/// provider until their lock runs out, so they still count against the tenant's limit.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct UnnamedSegment {
    /// The local segment the file held (by then possibly reclaimed). The row's key is the
    /// file id: a segment sent twice is two files.
    pub segment: String,
    pub sealed_bytes: u64,
    /// 1 on a version's first segment, else 0: the limit counts versions, as
    /// `max_objects` does, and bytes bound the rest (`MIN_PART_SIZE`).
    pub files: u64,
    /// Unix secs the upload finished: when its lock began.
    pub sent_unix: u64,
}

/// How a [`mark_sent`](crate::ObjectStore::mark_sent) ended. A customer's overwrite or
/// delete racing the sender is normal, not an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkOutcome {
    /// The version is now the key's sent one; the one it replaced went to the outbox.
    Named,
    /// It already was (a repeat after a crash): nothing changed.
    AlreadyNamed,
    /// The key was deleted (or recreated) since, a newer version is already named, or the
    /// live one is remote: the version's files went to the outbox.
    Stale,
}

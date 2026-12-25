//! The off-host backup of local files as the engine sees it: the versions waiting to go,
//! the sender's journal, and the outbox of sent files nothing names any more. The engine
//! uploads nothing itself; the server's sender does, and records each step here. See
//! `index::backup` for the state and why each step is crash-safe.

use crate::index::SegRef;
use crate::store::ObjectMeta;
use jkbase_common::copy_check::PartFacts;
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
    /// Each of `segments`' MD5 as it was read for its upload: `None` if not uploaded, or by a
    /// version of the sender that recorded none.
    pub md5s: Vec<Option<[u8; 16]>>,
    /// Unix secs its bytes last couldn't be read here, or weren't those stored, if the last try
    /// found so.
    pub unreadable_unix: Option<u64>,
}

impl BackupJob {
    /// Whether what was read of every segment is what the file was stored with; `None` while one
    /// is unread, or if its etag can't tell ([`ObjectMeta::holds`]).
    pub fn holds(&self) -> Option<bool> {
        let all: Option<Vec<_>> = self.md5s.iter().copied().collect();
        self.meta.holds(&all?)
    }
}

/// What ends a [`checked_source`](crate::ObjectStore::checked_source) whose bytes aren't those
/// the file was stored with: the inner error of the stream's last `io::Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Altered;

impl std::fmt::Display for Altered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the file's bytes are not those it was stored with")
    }
}

impl std::error::Error for Altered {}

impl Altered {
    pub fn error() -> std::io::Error {
        std::io::Error::other(Self)
    }

    /// Whether `e` is one.
    pub fn is(e: &std::io::Error) -> bool {
        e.get_ref().is_some_and(|e| e.is::<Self>())
    }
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

impl SentSegment {
    /// What the copy's part list must say alike of this file.
    pub fn facts(&self) -> PartFacts<'_> {
        // Every field is named: a new one is compared too, or left out here on purpose.
        let Self {
            file_id,
            version_id,
            sealed_size,
            sealed_sha256,
            inner_size,
            encoding,
            data_size,
            data_sha256,
            // The index's own note of where the part is listed.
            list: _,
        } = self;
        PartFacts {
            file_id: file_id.into(),
            version_id,
            sealed_size: *sealed_size,
            sealed_sha256,
            inner_size: *inner_size,
            encoding,
            data_size: *data_size,
            data_sha256,
        }
    }
}

/// One upload of a group's, about to begin ([`ObjectStore::begin_group_send`](super::ObjectStore)).
#[derive(Clone, Debug)]
pub struct GroupUpload {
    pub job: BackupJob,
    /// The segment of `job` it holds.
    pub segment: String,
    pub file_id: String,
    pub sealed_size: u64,
}

/// One upload of a group's at the provider: `job`'s last segment to go, read with MD5 `md5`.
#[derive(Clone, Debug)]
pub struct GroupSent {
    pub job: BackupJob,
    pub segment: String,
    pub sent: SentSegment,
    pub md5: [u8; 16],
}

/// An upload begun and not finished: after a restart the server asks the provider whether
/// `file_id` arrived, then finishes or abandons it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSend {
    pub segment: String,
    pub file_id: String,
    /// Unix secs the send began.
    pub since: u64,
    /// What the upload seals to, as journalled: what it counts if it can only be counted.
    pub sealed_size: u64,
    pub bucket: String,
    pub key: String,
    /// The version it was sent for ([`BackupJob::change`]).
    pub change: u64,
    /// The segment as that version's manifest holds it, if the version is still the key's
    /// live one and the segment still local: the bytes a check of the upload reseals. `None`
    /// once the version is gone: its file is only to be counted, never named.
    pub live: Option<SegRef>,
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

/// One bounded step of [`settle_uploads`](crate::ObjectStore::settle_uploads).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettlePage {
    /// Sent files of versions neither named nor live, moved to the outbox.
    pub moved: usize,
    /// Sent files of live versions not named (a send let go of, or cut by a restart), keyed
    /// by file id: nothing else counts them until the version is named.
    pub unnamed: Vec<(String, UnnamedSegment)>,
    /// The segment id to resume after; `None` once the last row was read.
    pub next: Option<String>,
}

/// How a [`mark_sent`](crate::ObjectStore::mark_sent) ended. A customer's overwrite or
/// delete racing the sender is normal, not an error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkOutcome {
    /// The version is now the key's sent one; the one it replaced went to the outbox. What was
    /// read for its uploads is what the file was stored with.
    Named,
    /// As [`Self::Named`], but nothing recorded tells whether what was read is what was stored.
    NamedUnchecked,
    /// What was read for its uploads is not what the file was stored with: nothing changed, and
    /// an older version named stays so.
    Altered,
    /// It already was (a repeat after a crash): nothing changed.
    AlreadyNamed,
    /// The key was deleted (or recreated) since, a newer version is already named, or the
    /// live one is remote: the version's files went to the outbox.
    Stale,
}

/// Live versions a [`BackupView`] lists by name; past it they are only counted.
pub const MAX_NOT_BACKED_UP_LISTED: usize = 1000;

/// What an index copy for the off-host backup names, read in the same transaction as the
/// copy ([`backup_snapshot`](crate::ObjectStore::backup_snapshot)). The copy holds only
/// versions already off-host: a key's sent version, or a slow-tier (all-remote) one. Small
/// whatever the root holds: the parts are read from the copy itself
/// ([`BackupCopyReader`](crate::BackupCopyReader)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupView {
    /// The swap sequence number the copy holds: once a check of the copy confirms it,
    /// [`release_local_after`](crate::ObjectStore::release_local_after) takes this.
    pub seq: u64,
    /// The `backup.change_seq` number of the last live-row change the copy reflects.
    pub change: u64,
    /// The `backup.copy_seq` the copy holds: what
    /// [`record_backup_copied`](crate::ObjectStore::record_backup_copied) takes once it is
    /// off-host.
    pub copy_seq: u64,
    /// Sent files the copy's local segments are in, one per segment (its `segment_sent`).
    /// Slow-tier segments are never parts: the slow tier is their off-host copy.
    pub parts: u64,
    /// Live versions in the index the copy was made from, whether or not the copy holds them.
    pub live_files: u64,
    /// The first [`MAX_NOT_BACKED_UP_LISTED`] live versions the copy doesn't hold, in key
    /// order: never sent yet, or slow-class with bytes still local (the mover's to take,
    /// never the sender's).
    pub not_backed_up: Vec<NotBackedUp>,
    /// All of them.
    pub not_backed_up_count: u64,
    /// Sealed bytes of the parts, and versions they make up: equal to
    /// [`backup_named`](crate::ObjectStore::backup_named) at the same instant.
    pub named_bytes: u64,
    pub named_files: u64,
    /// Of `named_files`, those whose bytes nothing showed to be what was stored: their etag can't
    /// tell, or they were sent before that was looked at.
    pub unchecked_files: u64,
}

/// One local segment a copy names, and the off-host file holding it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ViewPart {
    pub segment: String,
    pub sent: SentSegment,
}

/// A live version an index copy doesn't hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotBackedUp {
    pub bucket: String,
    pub key: String,
    pub size: u64,
    pub storage_class: crate::store::StorageClass,
    /// An older version of the key is in the copy in its place.
    pub older_named: bool,
}

/// Live versions queued to go off-host. Slow-class ones still local are not among them: the
/// slow tier is their off-host copy ([`TierUsage`](crate::TierUsage) counts them).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaitingFiles {
    pub files: u64,
    pub bytes: u64,
    /// Unix secs since about when the longest waiting has; `None` with nothing waiting.
    pub since_unix: Option<u64>,
    /// Of `files`, those whose bytes couldn't be read here when last tried, or weren't those
    /// stored.
    pub unreadable: u64,
}

/// How a root's backup stands, read as of one instant, so no figure knows of a change another
/// doesn't.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackupStanding {
    pub waiting: WaitingFiles,
    pub tier: crate::TierUsage,
    /// See [`backup_copy_seq`](crate::ObjectStore::backup_copy_seq).
    pub copy_seq: u64,
    pub copied_seq: Option<u64>,
}

/// One of them. The names are the tenant's: escape them before a terminal, a log or a mail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingFile {
    pub bucket: String,
    pub key: String,
    pub bytes: u64,
    /// Unix secs since which some version of it has been off-host nowhere, not when the live
    /// one was written: overwriting a file doesn't make its backup any newer.
    pub since_unix: Option<u64>,
    /// An older version was sent. A restore brings that one back only from an index copy that
    /// names it, and none may yet.
    pub older_sent: bool,
    /// Its bytes couldn't be read here when last tried, or weren't those stored (`altered`).
    pub unreadable: bool,
    pub altered: bool,
}

/// One page of them, first to be sent first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitingPage {
    pub files: Vec<WaitingFile>,
    /// What to pass for the next page; `None` after the last.
    pub next: Option<String>,
}

/// The queued files that have waited too long.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverdueFiles {
    pub files: u64,
    pub bytes: u64,
    pub since_unix: Option<u64>,
    /// Every queued file was looked at; else these are only the least there are.
    pub all_read: bool,
    /// All the queued whose bytes couldn't be read here when last tried, overdue or not.
    pub unreadable: u64,
    /// All the queued whose bytes could, but weren't those stored.
    pub altered: u64,
}

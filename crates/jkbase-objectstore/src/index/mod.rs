//! The index half of the object store: one redb file per project (`{root}/.index.redb`)
//! that is the single source of truth for which buckets, objects and multipart uploads
//! exist and which segments hold their bytes. Every visible change is one write
//! transaction; bytes are written before the transaction that makes them reachable and
//! deleted only after the one that makes them unreachable, so a crash can leak a segment
//! but never expose a torn object.
//!
//! Segment lifecycle (never requires listing the byte store, which may be remote):
//! `pending` (id recorded before a byte is written) → referenced by an object or part row
//! → `garbage` (unreachable). Garbage is deletable at once; the store deletes it right
//! after the transaction that retired it unless a GET in this process still has it
//! pinned (see `store::Pins`), and the sweeper retries what is left. A pending id older
//! than [`PENDING_ORPHAN_AGE`] is a write that crashed before committing. Every mutation
//! returns the ids it retired.
//!
//! The slow tier adds a second lifecycle for remote segments, which the server's mover
//! writes and deletes (see `mover` and `remote_gc`): `remote_pending` (recorded before the
//! first remote byte) → referenced by a manifest → `remote_garbage` until every copy is
//! confirmed deleted. The local segments a move replaces wait in `local_awaiting_backup`
//! until an index backup that includes the move is off-host, then become garbage.
//!
//! Every function here is blocking; the store calls them on the blocking pool. Values are
//! JSON so a field added later reads back from an older row (`#[serde(default)]`).
//!
//! Off-host backup of local files keeps its own state beside the live rows (see
//! `backup`): which version of each key last reached the backup bucket, which are queued
//! to go, which uploads are in flight, and which sent files nothing names any more.
//!
//! Split by responsibility: `buckets` (bucket rows + CORS), `gc` (pending/garbage segment
//! lifecycle), `objects` (object rows and manifests), `list` (ListObjectsV2 scans),
//! `multipart` (uploads and parts), `keys` (row-key encodings and small codecs),
//! `tier` (per-tier totals and the move queue, kept in step with every manifest),
//! `mover` (remote pending, the swap, release after backup), `remote_gc` (remote garbage
//! and the project-delete handover), `backup` (the backup state every live-row change
//! keeps), `backup_send` (the sender's journal and what it reads), `snapshot` (raw
//! consistent copies), `backup_view` (the copy a backup ships: only what is off-host),
//! `backup_copy` (the part lists copies name, and reading a copy back), `backup_lost` (a part
//! the provider lost: unnamed and sent again), `backup_waiting` (what waits to go off-host,
//! and since when), `copy_check` (the backup keeper's verdict on a copy), `ready` (no repair after
//! a planned restart).

mod backup;
mod backup_copy;
mod backup_group;
mod backup_lost;
mod backup_send;
mod backup_waiting;
mod buckets;
mod copy_check;
mod gc;
mod keys;
mod list;
mod mover;
mod multipart;
mod objects;
mod ready;
mod release;
mod remote_gc;
mod restore;
mod tier;

use crate::cors::CorsConfig;
use crate::store::{
    CompleteOptions, ListV2Page, MoveJob, MultipartUpload, ObjectError, ObjectMeta, RemoteCopy,
    RemoteGarbage, RemotePlacement, StorageClass, TierUsage, UploadInfo,
};
use jkbase_pace::blocking::off_the_runtime;
use jkbase_pace::priority::{AtNormal, DropAtNormal, Normal};
use jkbase_pace::scratch::ScratchDb;
use md5::{Digest, Md5};
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

pub use backup_copy::{BackupCopyReader, PartListRow, PartsByFile};
#[cfg(test)]
pub(crate) use backup_view::{Fate, TABLE_FATES};
pub use copy_check::{CopyFault, judge_backup_copy};
use gc::{retire_local, retire_segments};
use keys::*;
pub(crate) use mover::RELEASE_BATCH;
pub(crate) use ready::exit_is_near;
pub use release::ReleaseCandidate;
use remote_gc::RemotePendingRow;
pub use restore::{CheckedCopy, check_backup_copy};
use tier::{replace_object, segments_of};

type Result<T> = std::result::Result<T, ObjectError>;

const BUCKETS: TableDefinition<&str, &[u8]> = TableDefinition::new("buckets");
/// `bucket \0 key` → [`ObjectMeta`]. Neither half can contain NUL, so byte order within
/// a bucket is S3's key order.
const OBJECTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("objects");
/// `bucket \0 key` → `Vec<SegRef>`, apart from the metadata so HEAD and LIST never parse
/// a manifest (up to 10 000 entries for a multipart object).
const MANIFESTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("manifests");
/// `bucket \0 upload_id` → [`UploadInfo`].
const UPLOADS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("uploads");
/// `upload_id \0 part_number (u32 BE)` → [`PartRow`].
const PARTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("parts");
/// segment id → unix secs the write began.
const PENDING: TableDefinition<&str, u64> = TableDefinition::new("pending");
/// segment id → unix secs it became unreachable.
const GARBAGE: TableDefinition<&str, u64> = TableDefinition::new("garbage");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
/// remote segment id → [`RemotePendingRow`]: copies being written by the mover.
const REMOTE_PENDING: TableDefinition<&str, &[u8]> = TableDefinition::new("remote_pending");
/// remote segment id → [`RemoteGarbageRow`]. Apart from `garbage`, whose `u64` value can't
/// be retyped in place, and because remote rows need the copies to delete.
const REMOTE_GARBAGE: TableDefinition<&str, &[u8]> = TableDefinition::new("remote_garbage");
/// local segment id → the index sequence number of the swap that replaced it (never a
/// clock reading). Not garbage yet: the index backups taken before the swap still name
/// it, so it is freed only once one taken after is off-host
/// ([`Index::release_local_after`]).
const AWAITING_BACKUP: TableDefinition<&str, u64> = TableDefinition::new("local_awaiting_backup");
/// Every remote segment id a live manifest names, kept by [`replace_object`] beside the
/// totals, so refusing a reused id needs no scan of the manifests.
const REMOTE_LIVE: TableDefinition<&str, ()> = TableDefinition::new("remote_live");
/// `bucket \0 key` → the local [`SegRef`]s of a slow-class object still on local disk:
/// the mover's queue, kept in step with every manifest change.
const TO_MOVE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("to_move");
/// swap sequence number → [`release::MovedRow`]: what a swap replaced with what, kept while
/// its local segments await release, so the server can check the remote copies before it
/// frees them, and put the local ones back if a copy is lost ([`Index::restore_local`]).
const MOVED: TableDefinition<u64, &[u8]> = TableDefinition::new("moved");
/// remote segment id → the `moved` row (swap sequence number) that installed it, kept in step
/// with `moved`, so a lost copy finds its swap without a scan ([`Index::restore_local`]).
const MOVED_BY_REMOTE: TableDefinition<&str, u64> = TableDefinition::new("moved_by_remote");
/// `bucket \0 key` → [`backup::KeyState`]: when the key's current incarnation was born,
/// last changed and began waiting to be sent, in `backup.change_seq` numbers. Gone with the
/// key, so a recreated key is born anew and no send of an older incarnation can be named
/// for it.
const KEY_STATE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("key_state");
/// `{queued_at:020} \0 bucket \0 key` → `()`: keys whose live version waits to go off-host,
/// one entry each, longest waiting first. The fixed-width number frames the tenant's key,
/// which follows it.
const BACKUP_QUEUE: TableDefinition<&[u8], ()> = TableDefinition::new("backup_queue");
/// `bucket \0 key` → [`backup::SentRow`]: the newest version of the key whose every
/// segment is off-host. Local manifests only; a remote one is its own off-host copy.
const BACKUP_SENT: TableDefinition<&[u8], &[u8]> = TableDefinition::new("backup_sent");
/// local segment id → [`backup::SegmentSentRow`]: the off-host file holding it.
const SEGMENT_SENT: TableDefinition<&str, &[u8]> = TableDefinition::new("segment_sent");
/// local segment id → [`backup::SendPendingRow`]: an upload begun, recorded before its
/// first byte, so a crash leaves a name to resolve at the provider.
const SEND_PENDING: TableDefinition<&str, &[u8]> = TableDefinition::new("send_pending");
/// off-host file id → [`crate::store::UnnamedSegment`]: sent files no `backup_sent` row
/// names any more, waiting for the server's ledger to take them (its outbox). By file, not
/// segment: a segment sent twice is two files, each locked and counted once.
const BACKUP_UNNAMED: TableDefinition<&str, &[u8]> = TableDefinition::new("backup_unnamed");
/// off-host file id → [`backup_copy::PartListRow`]: the sealed part lists index copies
/// name, each immutable once sent. A `segment_sent` row's `list` names one; a list with no
/// row here lists nothing (see `backup_copy`).
const PART_LISTS: TableDefinition<&str, &[u8]> = TableDefinition::new("part_lists");

/// Every table of the index, listed once: [`Index::open`] creates each and
/// [`Index::snapshot_to`] copies each, so a table added here is in every snapshot. A table
/// opened anywhere but left off this list makes the snapshot refuse rather than skip it.
/// Calls `$m!(args; TABLE, ...)`.
macro_rules! for_each_table {
    ($m:ident!($($arg:tt)*)) => {
        $m!($($arg)*; BUCKETS, OBJECTS, MANIFESTS, UPLOADS, PARTS, PENDING, GARBAGE, META,
            REMOTE_PENDING, REMOTE_GARBAGE, AWAITING_BACKUP, TO_MOVE, REMOTE_LIVE, MOVED,
            MOVED_BY_REMOTE, KEY_STATE, BACKUP_QUEUE, BACKUP_SENT, SEGMENT_SENT, SEND_PENDING,
            BACKUP_UNNAMED, PART_LISTS)
    };
}
// After the macro: `macro_rules!` is in scope only for text that follows it.
mod backup_view;
mod snapshot;

/// A pending segment this old is a write whose process died before committing. Must
/// exceed the longest a write can legitimately run (the 6 h upload ceiling plus idle
/// reads). A wall-clock jump can still make a live write look dead; [`Index::claim_due`]
/// then retires its id first, so that write fails its commit rather than reference bytes
/// being deleted.
pub(crate) const PENDING_ORPHAN_AGE: u64 = 12 * 3600;

/// S3's minimum size for every part of a multipart upload but the last. Without it an
/// object could be 10 000 one-byte segments: a 10 000-entry manifest and a file open per
/// segment on every GET of it.
pub(crate) const MIN_PART_SIZE: u64 = 5 * 1024 * 1024;

/// Part rows a project may have staged across all its unfinished uploads. Parts — even
/// zero-byte ones, which the byte quota doesn't see — each cost an index row and a segment
/// file until their upload completes or is swept, so they are capped (10 uploads' worth at
/// S3's 10 000-part maximum). Re-uploading an existing part number is always allowed.
#[cfg(not(test))]
pub(crate) const MAX_STAGED_PARTS: u64 = 100_000;
#[cfg(test)]
pub(crate) const MAX_STAGED_PARTS: u64 = 50;

/// Part rows retired per sweep transaction, so one tenant's abandoned uploads can't make
/// a single huge transaction or hold the sweeper away from every other project.
#[cfg(not(test))]
const SWEEP_PART_ROWS: usize = 10_000;
#[cfg(test)]
const SWEEP_PART_ROWS: usize = 20;

/// Page cache per open index. redb's default (1 GiB) is per database, and the server keeps
/// thousands of project stores open.
const CACHE_BYTES: usize = 8 * 1024 * 1024;

/// How every redb file here is opened, copies and scratch files included: a tenant decides how
/// big its index is, so none may fill redb's default cache.
fn db_builder() -> redb::Builder {
    let mut b = redb::Builder::new();
    b.set_cache_size(CACHE_BYTES);
    b
}

/// The first index layout; the legacy directory layout is 1 (see `legacy`).
pub(crate) const LAYOUT_V2: u64 = 2;
/// Layout 2 plus the slow tier: storage classes, remote segments, the tier totals and the
/// tables below `meta`. ROLL-FORWARD ONLY. A layout-2 binary reopening a layout-3 index
/// does not refuse it (it only checks `< 2`, for migration): it ignores the new tables,
/// so it would read a remote segment as a missing local file, retire one into local
/// `garbage` (its remote copies then leak, never deleted), and leave the totals stale
/// with their marker still set, so a later roll-forward would not recount them. Any
/// rollback must therefore restore an index backup from before the upgrade.
pub(crate) const LAYOUT_V3: u64 = 3;
/// Layout 3 plus the off-host backup state (`key_state` to `backup_unnamed`). On the first
/// open of an older index every live local standard object is queued ([`backup::queue_all`]).
/// Rollback-safe: a layout-3 binary refuses it (it checks `> 3`), so it can never change a
/// live row without moving the queue and counters with it.
pub(crate) const LAYOUT_V4: u64 = 4;
/// Layout 4 plus since when each key waits to go off-host, and how many bytes do. On the first
/// open of a layout-4 index the wait of every key off-host nowhere starts then
/// ([`backup_waiting::date_queue`]). A layout-4 binary refuses it: its overwrites would drop
/// the times and leave the bytes wrong. No copy holds either, so one of layout 4 still
/// restores ([`check_backup_copy`]); whatever checks copies must take every layout from 4 on.
pub(crate) const LAYOUT_V5: u64 = 5;
/// Layout 5 plus which queued keys were found unreadable here, and how many. A layout-5 index has
/// none, so its first open only stamps it. A layout-5 binary refuses it: its overwrites would
/// leave the count wrong, and it makes no copy of an index with a `meta` key it doesn't know. No
/// copy holds a mark either.
pub(crate) const LAYOUT_V6: u64 = 6;
/// The layout this binary writes, and the newest it will open: [`Index::open`] refuses
/// a newer one, so the next bump can't be silently misread by this binary.
pub(crate) const LAYOUT: u64 = LAYOUT_V6;

#[derive(Serialize, Deserialize, Default)]
struct BucketRow {
    created: u64,
    #[serde(default)]
    cors: Option<CorsConfig>,
}

/// One segment of an object, in object order. Local unless `remote` says where its copies
/// are; a local row serializes exactly as before the slow tier existed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SegRef {
    pub id: String,
    /// Plaintext bytes.
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemotePlacement>,
}

impl SegRef {
    pub fn local(id: impl Into<String>, size: u64) -> Self {
        SegRef {
            id: id.into(),
            size,
            remote: None,
        }
    }
}

/// An object as the store sees it: its metadata plus its segment manifest.
#[derive(Clone, Debug)]
pub(crate) struct ObjectRow {
    pub meta: ObjectMeta,
    pub segments: Vec<SegRef>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct PartRow {
    pub segment: String,
    pub size: u64,
    /// Raw MD5 of the part, hex. The multipart etag is md5 over the raw digests.
    pub md5: String,
}

/// What a mutation made unreachable: local segment ids (now in `garbage`, deletable at
/// once) and remote segments (now in `remote_garbage`, for the server to delete).
#[derive(Default, Debug)]
pub(crate) struct Retired {
    pub local: Vec<String>,
    pub remote: Vec<RemoteGarbage>,
}

impl Retired {
    pub fn local(ids: Vec<String>) -> Self {
        Retired {
            local: ids,
            remote: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.local.len() + self.remote.len()
    }
}

/// Asked before each commit whether it may go on.
#[cfg(feature = "test-support")]
pub(crate) type CommitHook = Box<dyn Fn() -> bool + Send>;

pub(crate) struct Index {
    db: Database,
    /// See [`Index::is_ready`].
    ready: AtomicBool,
    /// Whether opening it took a repair.
    #[cfg(test)]
    pub(crate) repaired: AtomicBool,
    #[cfg(feature = "test-support")]
    pub(crate) commit_hook: std::sync::Mutex<Option<CommitHook>>,
}

impl From<redb::Error> for ObjectError {
    fn from(e: redb::Error) -> Self {
        ObjectError::Io(std::io::Error::other(format!("index: {e}")))
    }
}

macro_rules! via_redb_error {
    ($($t:ty),*) => {$(
        impl From<$t> for ObjectError {
            fn from(e: $t) -> Self {
                redb::Error::from(e).into()
            }
        }
    )*};
}
via_redb_error!(
    redb::DatabaseError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError
);

/// A new scratch database in `file`, which is never synced ([`jkbase_pace::scratch`]).
fn new_scratch(file: std::fs::File) -> Result<Database> {
    Ok(db_builder().create_with_backend(ScratchDb::new(file)?)?)
}

/// Run `open` until the file's last user is done with it. The redb file lock outlives the last
/// handle by the moment its `Drop` takes to flush, so a reopen racing a close can briefly see
/// "already open": wait it out, up to 2 s. Then the error is a `ResourceBusy`: try again soon.
fn once_closed(
    open: impl Fn() -> std::result::Result<Database, redb::DatabaseError>,
) -> Result<Database> {
    let mut tries = 0;
    loop {
        match open() {
            Err(redb::DatabaseError::DatabaseAlreadyOpen) if tries < 100 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e @ redb::DatabaseError::DatabaseAlreadyOpen) => {
                let busy = std::io::ErrorKind::ResourceBusy;
                return Err(std::io::Error::new(busy, format!("index: {e}")).into());
            }
            r => return Ok(r?),
        }
    }
}

impl Index {
    /// Open (creating if absent) the index at `path`, with every table present so reads
    /// never meet a missing one.
    pub fn open(path: &Path) -> Result<Self> {
        let watch = ready::RepairWatch::default();
        let db = once_closed(|| watch.builder().create(path));
        watch.log(path, db.as_ref().err());
        let index = Self::over(db?, path)?;
        #[cfg(test)]
        index.repaired.store(watch.repaired(), SeqCst);
        Ok(index)
    }

    /// The index in `db`, whose file is at `path`.
    pub(crate) fn over(db: Database, path: &Path) -> Result<Self> {
        let (w, ready) = ready::begin_write(&db)?;
        macro_rules! open_tables {
            ($w:ident; $($t:ident),*) => {$( $w.open_table($t)?; )*};
        }
        for_each_table!(open_tables!(w));
        let layout = w.open_table(META)?.get("layout")?.map(|v| v.value());
        if let Some(v) = layout.filter(|&v| v > LAYOUT) {
            return Err(ObjectError::Io(std::io::Error::other(format!(
                "index {} has layout {v}, newer than this binary's {LAYOUT}: refusing to open",
                path.display()
            ))));
        }
        tier::ensure_totals(&w)?;
        // A layout-1 root (no stamp) is stamped by its migration, which must still run;
        // its objects arrive through `replace_object`, which queues them.
        if let Some(v) = layout.filter(|&v| (LAYOUT_V2..LAYOUT).contains(&v)) {
            if v <= LAYOUT_V3 {
                backup::queue_all(&w)?;
            } else if v < LAYOUT_V5 {
                backup_waiting::date_queue(&w)?;
            }
            w.open_table(META)?.insert("layout", LAYOUT)?;
        }
        w.commit()?;
        Ok(Self {
            db,
            ready: AtomicBool::new(ready),
            #[cfg(test)]
            repaired: Default::default(),
            #[cfg(feature = "test-support")]
            commit_hook: Default::default(),
        })
    }

    /// The one way to write to an open index. At normal priority, whoever calls: the tenant's own
    /// writes wait for the writer lock ([`jkbase_pace::priority`]). And off the runtime, as it waits
    /// for that lock and for the disk ([`jkbase_pace::blocking`]).
    fn write<T>(&self, f: impl FnOnce(&WriteTransaction) -> Result<T>) -> Result<T> {
        off_the_runtime(|| self.write_here(f))
    }

    fn write_here<T>(&self, f: impl FnOnce(&WriteTransaction) -> Result<T>) -> Result<T> {
        let mut ready = false;
        let w = AtNormal::make(Normal::enter(), || -> Result<_> {
            let (w, leaves_ready) = ready::begin_write(&self.db)?;
            ready = leaves_ready;
            Ok(w)
        })?;
        // An Err drops `w`, which aborts the transaction: nothing partial is committed.
        let v = f(&w)?;
        #[cfg(feature = "test-support")]
        if let Some(go_on) = &*self.commit_hook.lock().unwrap()
            && !go_on()
        {
            return Err(ObjectError::Io(std::io::Error::other(
                "injected commit failure",
            )));
        }
        w.end(WriteTransaction::commit)?;
        if ready {
            self.ready.store(true, SeqCst);
        }
        Ok(v)
    }

    /// Run `f` inside a write transaction.
    #[cfg(test)]
    pub fn write_probe<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.write(|_| f())
    }

    pub fn layout(&self) -> Result<u64> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(META)?.get("layout")?.map_or(1, |v| v.value()))
    }

    pub fn set_layout(&self, v: u64) -> Result<()> {
        self.write(|w| {
            w.open_table(META)?.insert("layout", v)?;
            Ok(())
        })
    }

    /// Segments still pending or awaiting deletion as garbage, read without retiring any
    /// (unlike [`claim_due`](Self::claim_due)). Zero once every release has fully finished.
    #[cfg(test)]
    pub fn unreleased_count(&self) -> Result<u64> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(PENDING)?.len()? + r.open_table(GARBAGE)?.len()?)
    }
}

// ---- transaction helpers ----------------------------------------------------

fn require_bucket(w: &WriteTransaction, bucket: &str) -> Result<()> {
    if w.open_table(BUCKETS)?.get(bucket)?.is_none() {
        return Err(ObjectError::NoSuchBucket(bucket.to_string()));
    }
    Ok(())
}

fn require_upload(w: &WriteTransaction, bucket: &str, upload_id: &str) -> Result<UploadInfo> {
    require_bucket(w, bucket)?;
    let t = w.open_table(UPLOADS)?;
    let v = t
        .get(upload_key(bucket, upload_id).as_slice())?
        .ok_or_else(|| ObjectError::NoSuchUpload(upload_id.to_string()))?;
    serde_json::from_slice(v.value()).map_err(|_| ObjectError::CorruptMeta(upload_id.to_string()))
}

/// Consume pending ids into a reference. A pending row that is gone means the sweeper
/// already judged the write dead and may be deleting its bytes: refuse rather than
/// reference a segment that might not exist.
fn take_pending<'a>(w: &WriteTransaction, ids: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut p = w.open_table(PENDING)?;
    for id in ids {
        if p.remove(id)?.is_none() {
            return Err(ObjectError::Io(std::io::Error::other(format!(
                "segment {id} is no longer pending"
            ))));
        }
    }
    Ok(())
}

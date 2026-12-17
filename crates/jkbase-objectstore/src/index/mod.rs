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
//! Every function here is blocking; the store calls them on the blocking pool. Values are
//! JSON so a field added later reads back from an older row (`#[serde(default)]`).
//!
//! Split by responsibility: `buckets` (bucket rows + CORS), `gc` (pending/garbage segment
//! lifecycle), `objects` (object rows and manifests), `list` (ListObjectsV2 scans),
//! `multipart` (uploads and parts), `keys` (row-key encodings and small codecs).

mod buckets;
mod gc;
mod keys;
mod list;
mod multipart;
mod objects;

use crate::cors::CorsConfig;
use crate::store::{ListV2Page, MultipartUpload, ObjectError, ObjectMeta, UploadInfo};
use md5::{Digest, Md5};
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

use gc::retire_manifest;
use keys::*;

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

/// The index layout this binary writes. The legacy directory layout is 1.
pub(crate) const LAYOUT_V2: u64 = 2;

#[derive(Serialize, Deserialize, Default)]
struct BucketRow {
    created: u64,
    #[serde(default)]
    cors: Option<CorsConfig>,
}

/// One segment of an object, in object order.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct SegRef {
    pub id: String,
    pub size: u64,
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

/// Segment ids a mutation made unreachable.
pub(crate) type Retired = Vec<String>;

pub(crate) struct Index {
    db: Database,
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

impl Index {
    /// Open (creating if absent) the index at `path`, with every table present so reads
    /// never meet a missing one.
    pub fn open(path: &Path) -> Result<Self> {
        // The redb file lock outlives the last handle by the moment its `Drop` takes to
        // flush, so a reopen racing a close can briefly see "already open": wait it out.
        let mut tries = 0;
        let db = loop {
            match redb::Builder::new()
                .set_cache_size(CACHE_BYTES)
                .create(path)
            {
                Err(redb::DatabaseError::DatabaseAlreadyOpen) if tries < 100 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                r => break r?,
            }
        };
        let w = db.begin_write()?;
        {
            w.open_table(BUCKETS)?;
            w.open_table(OBJECTS)?;
            w.open_table(MANIFESTS)?;
            w.open_table(UPLOADS)?;
            w.open_table(PARTS)?;
            w.open_table(PENDING)?;
            w.open_table(GARBAGE)?;
            w.open_table(META)?;
        }
        w.commit()?;
        Ok(Self { db })
    }

    fn write<T>(&self, f: impl FnOnce(&WriteTransaction) -> Result<T>) -> Result<T> {
        let w = self.db.begin_write()?;
        // An Err drops `w`, which aborts the transaction: nothing partial is committed.
        let v = f(&w)?;
        w.commit()?;
        Ok(v)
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

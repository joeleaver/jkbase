//! The object store engine: [`ObjectStore`] over a transactional index plus a segment
//! store. Split by responsibility:
//!
//! - `error`, `types`: the error enum and the public metadata / page types.
//! - `body`: [`ObjectBody`], a pinned, streamable view of one object's bytes.
//! - `shared`: the per-root state behind a handle, and the read pins that keep
//!   segments alive for in-flight readers.
//! - `pending`: a segment recorded pending whose row is not committed yet.
//! - `multipart`: the multipart-upload operations (a second `impl ObjectStore`).
//! - `upload`: the streaming write loop and its time budgets.
//! - `copy`: how many server-side copies run at once, and the bytes of one.
//! - `content_hash`: the SHA-256 of an object stored without one.
//! - `ids`, `validate`: id/time helpers and bucket/key/upload-id validation.
//! - `restore`: what a hand restore from the off-host backup asks of a staged root.
//! - `tier`, `tier_types`: the slow tier's API and types; `backup`, `backup_types`: the
//!   off-host backup's; `warm`: the index read ahead of its snapshot.
//! - `ready`: open indexes made ready for a planned restart.

mod backup;
mod backup_types;
mod body;
mod content_hash;
mod copy;
mod error;
mod ids;
mod multipart;
mod pending;
mod ready;
mod restore;
mod shared;
#[cfg(test)]
mod tests;
mod tier;
mod tier_types;
mod types;
mod upload;
mod validate;
mod warm;

#[cfg(feature = "test-support")]
pub use backup::test_support::ReadFault;
pub use backup_types::{
    Altered, BackupJob, BackupStanding, BackupView, GroupSent, GroupUpload,
    MAX_NOT_BACKED_UP_LISTED, MarkOutcome, NotBackedUp, OverdueFiles, PendingSend, SentSegment,
    SettlePage, UnnamedSegment, ViewPart, WaitingFile, WaitingFiles, WaitingPage,
};
pub use body::{LocalObject, ObjectBody};
pub(crate) use copy::{CopyTurn, copied};
pub use error::ObjectError;
pub(crate) use ids::{new_id, now_secs};
pub use ready::{Readied, ready_open_indexes};
pub use restore::NamedObject;
pub use shared::let_go;
pub use tier_types::{
    MoveJob, ObjectChange, ObjectChangedHook, OpenOptions, RemoteCopy, RemoteGarbage,
    RemotePlacement, RemoteReader, RemoteRecord, RemoteRetiredHook, RemoteState, RestoreOutcome,
    SwapOutcome, TierUsage,
};
pub(crate) use types::UploadInfo;
pub use types::{
    CompleteOptions, ListPage, ListV2Page, MultipartUpload, ObjectMeta, PutOptions, StorageClass,
};

/// A fresh segment id, for the mover to name a remote segment before its first byte (the
/// id is bound into the copies' encryption). Unique on this host; never derived from
/// content or tenant input.
pub fn new_segment_id() -> String {
    new_id()
}
pub(crate) use validate::{validate_bucket, validate_key};

use crate::cors::CorsConfig;
use crate::index::{Index, ObjectRow, PartRow, Retired, SegRef};
use crate::segments::{LocalSegments, file_ident};
use error::Result;
use ids::hex;
use jkbase_pace::priority::{DropAtNormal, Normal};
use pending::PendingSegment;
use shared::{OPEN, PinGuard, Pins, Shared};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncRead;
use upload::{Written, write_stream};
use validate::validate_upload_id;

/// The index file and segment directory under a project's store root. Dot-prefixed: a
/// layout-1 bucket directory can't start with `.`, so neither can collide with one.
const INDEX_FILE: &str = ".index.redb";
const SEGMENTS_DIR: &str = ".segments";

/// Concurrent listings of one store (one project). A listing is an index range scan now,
/// but a delimiter-less scan of a large bucket still reads up to `max_keys` rows; extra
/// requests wait their turn rather than multiply that work. They are not refused.
const MAX_CONCURRENT_LISTS: usize = 4;

/// A tenant object store rooted at `root` (one per project): a transactional index of
/// buckets, objects and uploads, plus the segments that hold the bytes. See
/// `docs/storage-scale-out-design.md`.
pub struct ObjectStore {
    inner: Arc<Shared>,
}

/// At most this many segments are deleted per store per sweep, so one tenant's churn
/// can't hold the sweeper away from every other project.
const SWEEP_BATCH: usize = 10_000;

impl ObjectStore {
    /// Open (creating if absent) the object store rooted at `root`, migrating any
    /// layout-1 content found there. Blocking — call it off the async workers; cheap
    /// once a root has been migrated.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(root, OpenOptions::default())
    }

    /// [`open`](Self::open), installing the server's slow-tier seams. One store per root
    /// per process: what `opts` sets applies to every handle on the root, and a `None`
    /// keeps what an earlier open installed.
    pub fn open_with(root: impl AsRef<Path>, opts: OpenOptions) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        // Whoever opens this root meanwhile waits for the slot.
        let _normal = Normal::enter();
        let slot = {
            let mut open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
            // Drop slots nobody holds or is opening (a slot being opened is locked).
            open.retain(|_, s| {
                Arc::strong_count(s) > 1 || s.try_lock().map_or(true, |w| w.strong_count() > 0)
            });
            open.entry(root.clone()).or_default().clone()
        };
        let mut slot = slot.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(inner) = slot.upgrade()
            && inner.is_current()
        {
            inner.set_tier(opts);
            return Ok(Self { inner });
        }
        std::fs::create_dir_all(&root)?;
        let index_path = root.join(INDEX_FILE);
        let index = Index::open(&index_path)?;
        let ident = file_ident(&index_path)?;
        let local = Arc::new(LocalSegments::open(root.join(SEGMENTS_DIR))?);
        if crate::legacy::needs_migration(&root, &index)? {
            crate::legacy::migrate(&root, &index, &local)?;
        }
        let inner = Arc::new(Shared {
            index: DropAtNormal::new(index),
            segments: local,
            pins: Pins::default(),
            list_permits: tokio::sync::Semaphore::new(MAX_CONCURRENT_LISTS),
            copy_permits: Arc::new(tokio::sync::Semaphore::new(copy::COPIES_PER_STORE)),
            write_permit: Arc::new(tokio::sync::Semaphore::new(1)),
            index_path,
            ident,
            tier: Default::default(),
            #[cfg(feature = "test-support")]
            faults: Default::default(),
            #[cfg(feature = "test-support")]
            warm_hold: Default::default(),
        });
        inner.set_tier(opts);
        *slot = Arc::downgrade(&inner);
        Ok(Self { inner })
    }

    /// Whether this handle's index is still the one at its root. False once the root was
    /// deleted (and perhaps recreated) under it — e.g. a project deleted and re-registered
    /// with the same id: a cached handle must then be dropped and the store reopened, or
    /// writes would land in the previous incarnation's unlinked index.
    pub fn is_current(&self) -> bool {
        self.inner.is_current()
    }

    // ---- buckets ----------------------------------------------------------

    pub async fn create_bucket(&self, bucket: &str) -> Result<()> {
        validate_bucket(bucket)?;
        let bucket = bucket.to_string();
        self.inner
            .ixw(move |ix| ix.create_bucket(&bucket, now_secs()))
            .await
    }

    /// S3 refuses to delete a bucket that still holds objects or unfinished multipart
    /// uploads. The bucket's CORS config goes with it.
    pub async fn delete_bucket(&self, bucket: &str) -> Result<()> {
        validate_bucket(bucket)?;
        let bucket = bucket.to_string();
        self.inner.ixw(move |ix| ix.delete_bucket(&bucket)).await
    }

    pub async fn list_buckets(&self) -> Result<Vec<String>> {
        self.inner.ix(|ix| ix.list_buckets()).await
    }

    pub async fn bucket_exists(&self, bucket: &str) -> Result<bool> {
        validate_bucket(bucket)?;
        let bucket = bucket.to_string();
        self.inner.ix(move |ix| ix.bucket_exists(&bucket)).await
    }

    async fn require_bucket(&self, bucket: &str) -> Result<()> {
        if !self.bucket_exists(bucket).await? {
            return Err(ObjectError::NoSuchBucket(bucket.to_string()));
        }
        Ok(())
    }

    /// Validate names in S3's order for requests on an existing object or upload: a
    /// missing bucket is `NoSuchBucket` whatever is wrong with the key or upload id.
    async fn check_names(
        &self,
        bucket: &str,
        key: Option<&str>,
        upload_id: Option<&str>,
    ) -> Result<()> {
        validate_bucket(bucket)?;
        let bad = key
            .map(validate_key)
            .and_then(Result::err)
            .or_else(|| upload_id.map(validate_upload_id).and_then(Result::err));
        if let Some(e) = bad {
            self.require_bucket(bucket).await?;
            return Err(e);
        }
        Ok(())
    }

    // ---- per-bucket CORS config -------------------------------------------

    /// Store the bucket's CORS config (bucket must exist).
    pub async fn put_bucket_cors(&self, bucket: &str, cfg: &CorsConfig) -> Result<()> {
        validate_bucket(bucket)?;
        let (bucket, cfg) = (bucket.to_string(), cfg.clone());
        self.inner
            .ixw(move |ix| ix.set_cors(&bucket, Some(cfg)))
            .await
    }

    /// The bucket's CORS config, or `None` if unset. An unreadable config reads as
    /// `None` (fail-open to "no CORS"): it governs only the tenant's own bucket, so the
    /// worst case is their browser client loses access, never a cross-tenant leak.
    pub async fn get_bucket_cors(&self, bucket: &str) -> Result<Option<CorsConfig>> {
        validate_bucket(bucket)?;
        let bucket = bucket.to_string();
        self.inner.ix(move |ix| ix.get_cors(&bucket)).await
    }

    /// Remove the bucket's CORS config (idempotent).
    pub async fn delete_bucket_cors(&self, bucket: &str) -> Result<()> {
        validate_bucket(bucket)?;
        let bucket = bucket.to_string();
        self.inner.ixw(move |ix| ix.set_cors(&bucket, None)).await
    }

    // ---- segments ---------------------------------------------------------

    /// Stream `reader` into a new segment (recorded pending before its first byte).
    /// Returns the pending segment and what was written. On failure it is discarded.
    async fn write_segment<R: AsyncRead + Unpin>(
        &self,
        reader: &mut R,
        expected_sha256: Option<&str>,
        declared_len: Option<u64>,
    ) -> Result<(PendingSegment, Written)> {
        let id = new_id();
        let pid = id.clone();
        self.inner
            .ixw(move |ix| ix.add_pending(&[pid], now_secs()))
            .await?;
        let pending = PendingSegment {
            shared: self.inner.clone(),
            id: Some(id),
        };
        let written = match self.inner.segments.create(pending.id()).await {
            Ok(w) => write_stream(w, reader, expected_sha256, declared_len).await,
            Err(e) => Err(e.into()),
        };
        match written {
            Ok(written) => Ok((pending, written)),
            Err(e) => {
                pending.discard().await;
                Err(e)
            }
        }
    }

    /// Commit a row that consumes `pending`: on success its retired segments are
    /// reclaimed at once; on failure `pending` is let go.
    async fn commit_with<T: Send + 'static>(
        &self,
        pending: PendingSegment,
        f: impl FnOnce(&Index) -> Result<(T, Retired)> + Send + 'static,
    ) -> Result<T> {
        match self.inner.ixw(f).await {
            Ok((v, retired)) => {
                pending.take();
                let _ = self.inner.reclaim(retired).await;
                Ok(v)
            }
            Err(e) => {
                pending.discard().await;
                Err(e)
            }
        }
    }

    /// Delete the bytes of up to [`SWEEP_BATCH`] segments that are garbage (or pending
    /// past the orphan age) and that no reader holds, then forget them. Returns how many
    /// were reclaimed; one that is pinned or fails to delete is retried next sweep.
    pub async fn collect_garbage(&self) -> Result<usize> {
        let due = self
            .inner
            .ixw(|ix| ix.claim_due(now_secs(), SWEEP_BATCH))
            .await?;
        self.inner.reclaim(Retired::local(due)).await
    }

    // ---- objects ----------------------------------------------------------

    /// Stream `reader` into `bucket/key`, computing the MD5 etag as it goes (the
    /// body is never fully buffered). Overwrites any existing object atomically.
    ///
    /// `expected_sha256`: when `Some(hex)` (64-char lowercase hex), the SHA-256 of
    /// the streamed bytes is verified and `ContentSha256Mismatch` returned on
    /// mismatch. Pass `None` for UNSIGNED-PAYLOAD or STREAMING-* bodies (no check).
    ///
    /// Note: `aws-chunked` (STREAMING-AWS4-HMAC-SHA256-PAYLOAD) bodies are stored
    /// raw / not de-framed; our JS SDK uses UNSIGNED-PAYLOAD plain bodies.
    pub async fn put_object<R: AsyncRead + Unpin>(
        &self,
        bucket: &str,
        key: &str,
        reader: R,
        content_type: &str,
        expected_sha256: Option<&str>,
    ) -> Result<ObjectMeta> {
        self.put_object_capped(
            bucket,
            key,
            reader,
            content_type,
            None,
            expected_sha256,
            None,
        )
        .await
    }

    /// Like [`put_object`], but `declared_len` (the declared Content-Length) sizes the
    /// total upload deadline — see [`upload_deadline`]. Authenticated front-ends pass
    /// the declared length so a large single PUT over a slow link isn't capped at the
    /// small-upload floor; plain `put_object` (unknown length) uses the floor.
    ///
    /// The bytes an overwrite replaces are deleted as soon as the new row commits
    /// (unless a GET is still reading them), so overwrite churn never piles up
    /// unaccounted bytes on the shared disk.
    #[allow(clippy::too_many_arguments)]
    pub async fn put_object_capped<R: AsyncRead + Unpin>(
        &self,
        bucket: &str,
        key: &str,
        reader: R,
        content_type: &str,
        cache_control: Option<&str>,
        expected_sha256: Option<&str>,
        declared_len: Option<u64>,
    ) -> Result<ObjectMeta> {
        let opts = PutOptions {
            content_type: content_type.to_string(),
            cache_control: cache_control.map(str::to_string),
            expected_sha256: expected_sha256.map(str::to_string),
            declared_len,
            ..Default::default()
        };
        self.put_object_with(bucket, key, reader, opts).await
    }

    /// What refuses a PUT before its body is read, to spare the client sending it. For
    /// `create_only`, what counts is the commit's look.
    pub(crate) async fn check_put(&self, bucket: &str, key: &str, create_only: bool) -> Result<()> {
        validate_key(key)?;
        validate_bucket(bucket)?;
        self.require_bucket(bucket).await?;
        if create_only {
            let (b, k) = (bucket.to_string(), key.to_string());
            self.inner.ix(move |ix| ix.refuse_existing(&b, &k)).await?;
        }
        Ok(())
    }

    /// The general single PUT: [`put_object_capped`](Self::put_object_capped) plus the
    /// storage class, which the S3 router takes from `x-amz-storage-class` and the
    /// embedding server may force (a project's slow prefixes). Bytes always land local;
    /// a slow-class object is queued for the mover in the commit that makes it visible.
    pub async fn put_object_with<R: AsyncRead + Unpin>(
        &self,
        bucket: &str,
        key: &str,
        mut reader: R,
        opts: PutOptions,
    ) -> Result<ObjectMeta> {
        self.check_put(bucket, key, opts.create_only).await?;
        let (pending, written) = self
            .write_segment(
                &mut reader,
                opts.expected_sha256.as_deref(),
                opts.declared_len,
            )
            .await?;
        let row = ObjectRow {
            meta: ObjectMeta {
                key: key.to_string(),
                size: written.size,
                etag: hex(&written.md5),
                content_type: opts.content_type,
                last_modified: now_secs(),
                cache_control: opts.cache_control,
                storage_class: opts.storage_class,
                sha256: Some(written.sha256),
            },
            segments: vec![SegRef::local(pending.id(), written.size)],
        };
        let meta = row.meta.clone();
        let bucket = bucket.to_string();
        // The bucket can be deleted while the body streams; then the segment is let go.
        let inner = self.inner.clone();
        let create_only = opts.create_only;
        self.commit_with(pending, move |ix| {
            if create_only {
                // No other write runs beside this one, so a refused one tells the server of no
                // change: nothing is purged for it.
                ix.refuse_existing(&bucket, &row.meta.key)?;
            }
            let retired = inner.changing(&bucket, &row.meta.key, || {
                if create_only {
                    ix.create_object(&bucket, &row, now_secs())
                } else {
                    ix.commit_object(&bucket, &row, now_secs())
                }
            })?;
            Ok(((), retired))
        })
        .await?;
        Ok(meta)
    }

    /// Look up `bucket/key`, returning its metadata and a handle that streams its bytes.
    pub async fn get_object(&self, bucket: &str, key: &str) -> Result<(ObjectMeta, ObjectBody)> {
        self.check_names(bucket, Some(key), None).await?;
        let (inner, bucket, key) = (self.inner.clone(), bucket.to_string(), key.to_string());
        let find = move |_: &Index| inner.object(&bucket, &key);
        self.inner.ix(find).await
    }

    /// [`get_object`](Self::get_object) on the calling thread, for one with threads and limits of
    /// its own. Blocking.
    pub fn get_object_here(&self, bucket: &str, key: &str) -> Result<(ObjectMeta, ObjectBody)> {
        validate_bucket(bucket)?;
        validate_key(key)?;
        self.inner.object(bucket, key)
    }

    /// Whether `bucket/key` exists now. Blocking, as [`get_object_here`](Self::get_object_here).
    pub fn has_object_here(&self, bucket: &str, key: &str) -> Result<bool> {
        let _live = Normal::io();
        match self.inner.index.get_meta(bucket, key) {
            Ok(_) => Ok(true),
            Err(ObjectError::NoSuchBucket(_) | ObjectError::NoSuchKey(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub async fn head_object(&self, bucket: &str, key: &str) -> Result<ObjectMeta> {
        self.check_names(bucket, Some(key), None).await?;
        let (bucket, key) = (bucket.to_string(), key.to_string());
        self.inner.ix(move |ix| ix.get_meta(&bucket, &key)).await
    }

    /// The size of `bucket/key` if it currently exists, else `None` (a missing key or
    /// bucket is not an error). Lets the quota gate reserve only the NET delta of an
    /// overwrite, so re-PUTting an existing key can't false-trip the object/byte cap.
    pub async fn object_size(&self, bucket: &str, key: &str) -> Result<Option<u64>> {
        match self.head_object(bucket, key).await {
            Ok(meta) => Ok(Some(meta.size)),
            Err(ObjectError::NoSuchKey(_)) | Err(ObjectError::NoSuchBucket(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Idempotent (S3 DELETE returns success even if the key is absent). An absent key
    /// costs a read, never a write transaction.
    pub async fn delete_object(&self, bucket: &str, key: &str) -> Result<()> {
        let there = match self.head_object(bucket, key).await {
            Err(ObjectError::NoSuchKey(_)) => false,
            Err(e) => return Err(e),
            Ok(_) => true,
        };
        let (inner, bucket, key) = (self.inner.clone(), bucket.to_string(), key.to_string());
        if !there {
            let told = move |_: &Index| inner.tell(ObjectChange::Made, &bucket, &key);
            return self.inner.ix(told).await;
        }
        let retired = self
            .inner
            .ixw(move |ix| {
                inner.changing(&bucket, &key, || {
                    ix.delete_object(&bucket, &key, now_secs())
                })
            })
            .await?;
        let _ = self.inner.reclaim(retired).await;
        Ok(())
    }

    /// List objects in `bucket` whose key starts with `prefix`, sorted by key.
    ///
    /// Returns a page of up to `max_keys` objects (clamped to 1..=1000).
    /// `start_after`: skip all keys ≤ this value (both V1 marker and V2
    /// continuation-token are passed here by the HTTP layer). A thin delegate over
    /// [`list_v2`] with no delimiter (so `common_prefixes` is always empty).
    pub async fn list_objects(
        &self,
        bucket: &str,
        prefix: &str,
        start_after: Option<&str>,
        max_keys: usize,
    ) -> Result<ListPage> {
        let page = self
            .list_v2(bucket, prefix, None, start_after, max_keys)
            .await?;
        Ok(ListPage {
            objects: page.objects,
            is_truncated: page.is_truncated,
            next_continuation_token: page.next_continuation_token,
        })
    }

    /// List objects in `bucket` under `prefix`, optionally folding by `delimiter`.
    ///
    /// With `delimiter = Some("/")` this gives S3 ListObjectsV2-with-delimiter
    /// semantics: a key whose remainder after `prefix` contains the delimiter
    /// collapses into a single `common_prefixes` entry (`prefix + segment +
    /// delimiter`, the "folder" at this level); only keys with no further delimiter
    /// are returned as `objects`. Folders and objects share one sorted keyspace, so
    /// a page is the smallest `max_keys` of their merged order and `start_after`
    /// resumes after the previous page's last ENTRY (object key or folder marker).
    ///
    /// Bounded: O(max_keys) memory and index rows read, however many keys a folder
    /// holds.
    pub async fn list_v2(
        &self,
        bucket: &str,
        prefix: &str,
        delimiter: Option<&str>,
        start_after: Option<&str>,
        max_keys: usize,
    ) -> Result<ListV2Page> {
        validate_bucket(bucket)?;
        let max_keys = max_keys.clamp(1, 1000);
        // Never closed, so this only ever waits.
        let _scan = self.inner.list_permits.acquire().await;
        let (bucket, prefix) = (bucket.to_string(), prefix.to_string());
        let delimiter = delimiter.map(str::to_string);
        let start_after = start_after.map(str::to_string);
        self.inner
            .ix(move |ix| {
                ix.list(
                    &bucket,
                    &prefix,
                    delimiter.as_deref(),
                    start_after.as_deref(),
                    max_keys,
                )
            })
            .await
    }

    /// `(buckets, objects)` in this store — O(1), read from the index. Used by the
    /// server's per-project count quota.
    pub async fn usage_counts(&self) -> Result<(u64, u64)> {
        self.inner.ix(|ix| ix.counts()).await
    }

    /// In-flight multipart uploads across all buckets, capped at `cap`.
    pub async fn count_inflight_uploads(&self, cap: u64) -> Result<u64> {
        Ok(self.inner.ix(|ix| ix.upload_count()).await?.min(cap))
    }
}

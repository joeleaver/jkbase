//! An object that the host itself writes into a project's bucket, piece by piece, for the project's
//! owner: a mailbox's export (docs/managed-mailboxes-design.md §8.5).
//!
//! **As if the project had uploaded it**: under the same write gate (P0-DEL-1), quotas and storage
//! class, as a multipart upload, so nobody sees anything of it before it is whole. The gate is held
//! for one part at a time: the pieces may come from a slow guest, and a delete doesn't wait for one.

use super::slow::SlowRefusal;
use super::{MAX_INFLIGHT_UPLOADS, ObjectStoreService, ProjectEntry};
use anyhow::anyhow;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use jkbase_control::project_gate::ProjectWriteGuard;
use jkbase_control::store::QuotaLimits;
use jkbase_objectstore::{CompleteOptions, ObjectError, StorageClass};
use std::sync::Arc;

/// Of every part but the last; held in memory.
const PART: usize = 8 << 20;
/// The most an upload can come to: S3's 10,000 parts.
pub const MOST: u64 = 10_000 * PART as u64;

/// Where an object is to go.
#[derive(Debug, Clone)]
pub struct Target {
    pub project_id: String,
    pub tenant_id: String,
    pub bucket: String,
    pub key: String,
}

#[derive(Debug)]
pub enum UploadError {
    /// In words for the project's owner.
    Refused(String),
    /// Ours to look into.
    Broken(anyhow::Error),
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) => f.write_str(why),
            Self::Broken(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for UploadError {}

impl From<ObjectError> for UploadError {
    fn from(e: ObjectError) -> Self {
        match e {
            ObjectError::NoSuchBucket(_) => Self::Refused("the bucket is gone".into()),
            ObjectError::NoSuchUpload(_) => {
                Self::Refused("somebody ended its upload in the bucket".into())
            }
            e => Self::Broken(e.into()),
        }
    }
}

impl From<SlowRefusal> for UploadError {
    fn from(r: SlowRefusal) -> Self {
        Self::Refused(r.msg)
    }
}

/// What a quota's refusal means for a write that adds an object, or bytes.
fn refused(resp: &Response, adds_object: bool) -> UploadError {
    match resp.status() {
        StatusCode::INSUFFICIENT_STORAGE if adds_object => {
            UploadError::Refused("the project has as many objects as its quota allows".into())
        }
        StatusCode::INSUFFICIENT_STORAGE => {
            UploadError::Refused("the project's storage quota has no room for it".into())
        }
        other => UploadError::Broken(anyhow!("the quota check answered {other}")),
    }
}

/// Entered for one write: the project is there and its owner's.
struct Entered {
    gate: ProjectWriteGuard,
    entry: Arc<ProjectEntry>,
    quota: QuotaLimits,
}

impl ObjectStoreService {
    async fn enter(&self, to: &Target) -> Result<Entered, UploadError> {
        let gate = self.enter_owned(&to.project_id, &to.tenant_id).await;
        let gate = gate.ok_or_else(|| UploadError::Refused("the project is gone".into()))?;
        let entry = self.project_entry(&to.project_id).await;
        let entry = entry.map_err(|e| UploadError::Broken(e.into()))?;
        let quota = self.control.get_quota(&to.project_id);
        let quota = quota.map_err(UploadError::Broken)?;
        Ok(Entered { gate, entry, quota })
    }

    /// Whether the project has the bucket; not, for a name that none can have.
    pub async fn has_bucket(&self, to: &Target) -> Result<bool, UploadError> {
        let at = self.enter(to).await?;
        match at.entry.store.bucket_exists(&to.bucket).await {
            Err(ObjectError::InvalidBucketName(_)) => Ok(false),
            other => Ok(other?),
        }
    }

    /// The object's size, if it is there.
    pub async fn size_of(&self, to: &Target) -> Result<Option<u64>, UploadError> {
        let at = self.enter(to).await?;
        Ok(at.entry.store.object_size(&to.bucket, &to.key).await?)
    }

    /// End every upload to `to`, whoever began it, and give its bytes back.
    pub async fn drop_uploads(&self, to: &Target) -> Result<(), UploadError> {
        let at = self.enter(to).await?;
        let store = &at.entry.store;
        let mut any = false;
        for upload in store.list_multipart_uploads(&to.bucket).await? {
            if upload.key == to.key {
                match store.abort_multipart(&to.bucket, &upload.upload_id).await {
                    Ok(()) | Err(ObjectError::NoSuchUpload(_)) => any = true,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if any {
            self.invalidate_usage_sample(&at.entry);
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl ObjectStoreService {
    pub async fn store_of(&self, project: &str) -> Arc<jkbase_objectstore::ObjectStore> {
        self.project_entry(project).await.unwrap().store.clone()
    }
}

/// An upload under way. Dropped, it stays until [`ObjectStoreService::drop_uploads`].
pub struct HostUpload {
    storage: Arc<ObjectStoreService>,
    to: Target,
    id: String,
    /// Of the next part.
    buffer: Vec<u8>,
    parts: u32,
    bytes: u64,
}

impl HostUpload {
    pub async fn begin(
        storage: Arc<ObjectStoreService>,
        to: Target,
        content_type: &str,
    ) -> Result<Self, UploadError> {
        let at = storage.enter(&to).await?;
        let store = &at.entry.store;
        if store.count_inflight_uploads(MAX_INFLIGHT_UPLOADS).await? >= MAX_INFLIGHT_UPLOADS {
            let why = "the project has too many unfinished uploads";
            return Err(UploadError::Refused(why.into()));
        }
        let (project, headers) = (&to.project_id, HeaderMap::new());
        let class = storage.effective_class(project, &to.bucket, &to.key, &headers)?;
        let class = class.unwrap_or(StorageClass::Standard);
        if !class.is_standard() {
            // Refused now if there is no room at all.
            let tenant = Some(to.tenant_id.as_str());
            storage.reserve_slow(project, tenant, 0, &at.quota).await?;
        }
        let id = store.create_multipart_with(&to.bucket, &to.key, content_type, None, class);
        let id = id.await?;
        drop(at);
        Ok(Self {
            storage,
            to,
            id,
            buffer: Vec::with_capacity(PART),
            parts: 0,
            bytes: 0,
        })
    }

    pub async fn write(&mut self, mut piece: &[u8]) -> Result<(), UploadError> {
        while !piece.is_empty() {
            let (now, later) = piece.split_at(piece.len().min(PART - self.buffer.len()));
            self.buffer.extend_from_slice(now);
            piece = later;
            if self.buffer.len() == PART {
                self.flush().await?;
            }
        }
        Ok(())
    }

    /// Store what waits. Between the last piece and [`Self::complete`].
    pub async fn flush(&mut self) -> Result<(), UploadError> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let (storage, to) = (&self.storage, &self.to);
        let at = storage.enter(to).await?;
        let len = self.buffer.len() as u64;
        let refusal = storage
            .refresh_and_reserve(&at.entry, &to.project_id, len, false, &at.quota)
            .await;
        if let Some(resp) = refusal {
            return Err(refused(&resp, false));
        }
        let (number, piece) = (self.parts + 1, self.buffer.as_slice());
        let store = &at.entry.store;
        let stored = tokio::select! {
            r = store.upload_part_capped(&to.bucket, &self.id, number, piece, None, Some(len)) => {
                r.map_err(UploadError::from)
            }
            () = at.gate.draining() => Err(UploadError::Refused("the project is being deleted".into())),
        };
        if let Err(e) = stored {
            storage.release_reservation(&at.entry, len, false);
            return Err(e);
        }
        self.parts = number;
        self.bytes += len;
        self.buffer.clear();
        Ok(())
    }

    /// Stored so far.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Make an object of it. Run it to its end: dropped, or on an error, it may be there or not.
    pub async fn complete(self) -> Result<(), UploadError> {
        let (storage, to) = (&self.storage, &self.to);
        let at = storage.enter(to).await?;
        let (store, project) = (&at.entry.store, &to.project_id);
        let refusal = storage
            .refresh_and_reserve(&at.entry, project, 0, true, &at.quota)
            .await;
        if let Some(resp) = refusal {
            return Err(refused(&resp, true));
        }
        let parts: Vec<u32> = (1..=self.parts).collect();
        let done = async {
            let (class, staged) = store.upload_tier(&to.bucket, &self.id).await?;
            let mut allowed = 0;
            let mut _hold = None;
            if !class.is_standard() {
                let tenant = Some(to.tenant_id.as_str());
                _hold = Some(
                    storage
                        .reserve_slow(project, tenant, staged, &at.quota)
                        .await?,
                );
                allowed = staged;
            }
            let opts = CompleteOptions {
                slow_allowance: Some(allowed),
                ..Default::default()
            };
            let id = &self.id;
            store
                .complete_multipart_with(&to.bucket, &to.key, id, &parts, opts)
                .await?;
            store.hash_later(&to.bucket, &to.key);
            Ok(())
        };
        let done: Result<(), UploadError> = done.await;
        if done.is_err() {
            storage.release_reservation(&at.entry, 0, true);
        }
        done
    }
}

#[cfg(test)]
#[path = "tests/host_upload.rs"]
mod tests;

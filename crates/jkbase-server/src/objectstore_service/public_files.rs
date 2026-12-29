//! What the public files address reads (`jkbase_proxy::files`): a stranger's lookup of one object,
//! which only ever ends in a file the project's access map in force calls public.

use super::{ObjectStoreService, is_valid_project_id};
use anyhow::{Context, Result};
use async_trait::async_trait;
use jkbase_common::config::AccessClass;
use jkbase_control::store::Store;
use jkbase_objectstore::ObjectError;
use jkbase_proxy::files::{Found, PublicFile, PublicFiles};

/// `None`: there is no such project.
async fn class_of(
    control: &Store,
    project: &str,
    bucket: &str,
    key: &str,
) -> Result<Option<AccessClass>> {
    let control = control.clone();
    let [project, bucket, key] = [project, bucket, key].map(str::to_string);
    // The row is read and decoded each time; a map can be large.
    let read = move || {
        if control.get_project(&project)?.is_none() {
            return Ok(None);
        }
        let map = control.project_access_map(&project)?;
        anyhow::Ok(Some(map.class(&bucket, &key)))
    };
    (tokio::task::spawn_blocking(read).await?).context("reading the access map")
}

#[async_trait]
impl PublicFiles for ObjectStoreService {
    async fn open(&self, project: &str, bucket: &str, key: &str) -> Result<Found> {
        if !is_valid_project_id(project) {
            return Ok(Found::NoProject);
        }
        // Held for the lookup, not the download: a delete waits for it, then ends the download.
        // One that is under way already is as good as done.
        let Some(_gate) = self.gates.try_enter(project) else {
            return Ok(Found::Nothing);
        };
        match class_of(&self.control, project, bucket, key).await? {
            Some(AccessClass::Public) => {}
            Some(_) => return Ok(Found::Nothing),
            None => return Ok(Found::NoProject),
        }
        // Opening a store creates its root, which a stranger's request must not.
        let root = self.data_dir.join("objectstore").join(project);
        if !tokio::fs::try_exists(&root).await? {
            return Ok(Found::Nothing);
        }
        let entry = self.project_entry(project).await?;
        let (meta, body) = match entry.store.get_object(bucket, key).await {
            Ok(found) => found,
            Err(
                ObjectError::NoSuchBucket(_)
                | ObjectError::NoSuchKey(_)
                | ObjectError::InvalidBucketName(_)
                | ObjectError::InvalidKey(_)
                | ObjectError::SlowTierUnavailable,
            ) => return Ok(Found::Nothing),
            Err(e) => return Err(e).context("looking the object up"),
        };
        // The slow tier is never read for strangers: each such read costs its owner.
        if !meta.storage_class.is_standard() {
            return Ok(Found::Nothing);
        }
        let Some(local) = body.local() else {
            return Ok(Found::Nothing);
        };
        // This version may have been written after the key was closed: only a map that says public
        // now, with the version in hand, speaks for it.
        if !self.is_public(project, bucket, key).await? {
            return Ok(Found::Nothing);
        }
        Ok(Found::File(PublicFile {
            size: meta.size,
            etag: meta.etag,
            content_type: meta.content_type,
            cache_control: meta.cache_control,
            last_modified: meta.last_modified,
            parts: local.parts.clone(),
            pin: Box::new(local),
        }))
    }

    async fn is_public(&self, project: &str, bucket: &str, key: &str) -> Result<bool> {
        let class = class_of(&self.control, project, bucket, key).await?;
        Ok(class == Some(AccessClass::Public))
    }
}

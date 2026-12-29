//! What the public files address reads (`jkbase_proxy::files`): a stranger's lookup of one object,
//! which only ever ends in a file the project's access map in force calls public.
//!
//! Everything here blocks, on the address's own few threads, where what the disk reads is measured
//! and charged to the project. Nothing may move to the runtime's blocking pool: strangers choose
//! the keys, a large index reads the disk for each, and that pool is what the API and every
//! tenant's own requests run on.
//!
//! **Those threads are every project's, so nothing here waits for anything but the disk**, and for
//! a bounded number of reads. A store that isn't open is neither opened nor waited for
//! ([`super::opener`] does that), nor is one closed here ([`let_go`]). A delete under way is not
//! waited for (`try_enter`). An index is read beside its writer: redb's readers wait for no write
//! transaction and no sync, and the locks here are held for work in memory only. An object
//! rewritten, or a map replaced, during the lookup is looked at again a fixed number of times.

use super::{ObjectStoreService, ProjectEntry, is_valid_project_id};
use anyhow::{Context, Result, bail};
use jkbase_common::config::AccessClass;
use jkbase_control::project_gate::ProjectWriteGuard;
use jkbase_control::store::ProjectAccess;
use jkbase_objectstore::{ObjectError, let_go};
use jkbase_proxy::files::{Found, MapStamp, Opening, PublicFile, PublicFiles, Still};
use std::sync::Arc;

/// Lookups that may start over because the access map changed under them.
const TRIES: usize = 4;

enum StoreNow {
    Open(Arc<ProjectEntry>),
    NotOpen,
    None,
}

fn is_public(access: &ProjectAccess, bucket: &str, key: &str) -> bool {
    access.map.class(bucket, key) == AccessClass::Public
}

impl ObjectStoreService {
    /// The project's store. The caller holds the project's gate, so no delete removes it meanwhile.
    fn store_now(&self, project: &str, _gate: &ProjectWriteGuard) -> Result<StoreNow> {
        if let Some(entry) = self.opened(project) {
            return Ok(StoreNow::Open(entry));
        }
        let root = self.data_dir.join("objectstore").join(project);
        Ok(match root.try_exists()? {
            true => StoreNow::NotOpen,
            false => StoreNow::None,
        })
    }

    /// The object, if there is one that may be sent: any but one on the slow tier, which is never
    /// read for strangers, as each such read costs its owner.
    fn find(
        &self,
        project: &str,
        bucket: &str,
        key: &str,
        map: MapStamp,
        gate: &ProjectWriteGuard,
    ) -> Result<Found> {
        let entry = match self.store_now(project, gate)? {
            StoreNow::Open(entry) => entry,
            StoreNow::NotOpen => return Ok(Found::NotOpen),
            StoreNow::None => return Ok(Found::Nothing),
        };
        let found = entry.store.get_object_here(bucket, key);
        let_go(entry);
        let (meta, body) = match found {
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
        let standard = meta.storage_class.is_standard();
        let Some(mut local) = body.local().filter(|_| standard) else {
            return Ok(Found::Nothing);
        };
        Ok(Found::File(PublicFile {
            size: meta.size,
            etag: meta.etag,
            content_type: meta.content_type,
            cache_control: meta.cache_control,
            last_modified: meta.last_modified,
            parts: std::mem::take(&mut local.parts),
            pin: Box::new(local),
            map,
        }))
    }

    /// [`PublicFiles::open`]; `looked` runs between finding a version and the last look at the map.
    pub(super) fn open_public(
        &self,
        project: &str,
        bucket: &str,
        key: &str,
        mut looked: impl FnMut(),
    ) -> Result<Found> {
        if !is_valid_project_id(project) {
            return Ok(Found::NoProject);
        }
        // Held for the lookup, not the download: a delete waits for it, then ends the download.
        // One that is under way already is as good as done.
        let Some(gate) = self.gates.try_enter(project) else {
            return Ok(Found::Nothing);
        };
        for _ in 0..TRIES {
            let access = self.control.project_access(project);
            let Some(access) = access.context("reading the access map")? else {
                return Ok(Found::NoProject);
            };
            if !is_public(&access, bucket, key) {
                return Ok(Found::Nothing);
            }
            let found = self.find(project, bucket, key, access.stamp, &gate)?;
            if !matches!(found, Found::File(_)) {
                return Ok(found);
            }
            looked();
            // This version may have been written after the key was closed, and gone before it was
            // opened again. Only the very map that called the key public, still in force with the
            // version in hand, speaks for it.
            if self.control.project_access_stamp(project)? == Some(access.stamp) {
                return Ok(found);
            }
        }
        bail!("the access map changes too fast to read")
    }
}

impl PublicFiles for ObjectStoreService {
    fn open(&self, project: &str, bucket: &str, key: &str) -> Result<Found> {
        self.open_public(project, bucket, key, || {})
    }

    fn still_public(&self, project: &str, bucket: &str, key: &str, map: MapStamp) -> Result<Still> {
        let Some(gate) = self.gates.try_enter(project) else {
            return Ok(Still::Gone);
        };
        let mut now = self.control.project_access_stamp(project)?;
        // Decoded only if it is another.
        if now != Some(map) {
            let access = self.control.project_access(project)?;
            let public = access.filter(|access| is_public(access, bucket, key));
            now = public.map(|access| access.stamp);
        }
        let Some(now) = now else {
            return Ok(Still::Gone);
        };
        let entry = match self.store_now(project, &gate)? {
            StoreNow::Open(entry) => entry,
            StoreNow::NotOpen => return Ok(Still::NotOpen),
            StoreNow::None => return Ok(Still::Gone),
        };
        // Of whichever version: an overwritten file is sent to its end.
        let there = entry.store.has_object_here(bucket, key);
        let_go(entry);
        Ok(match there? {
            true => Still::Public(now),
            false => Still::Gone,
        })
    }

    fn open_store(self: Arc<Self>, project: &str) -> Opening {
        self.open_for_strangers(project)
    }
}

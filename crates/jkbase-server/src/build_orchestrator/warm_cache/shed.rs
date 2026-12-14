//! Deleting a project's per-target caches — Dockerfile layer caches (`df-*`) and Rust compile
//! caches (`cc-*`) — on purpose, not by the lineage rules: those of targets the project no
//! longer declares, after each build; and all of them when activation finds that a deploy fits
//! the storage quota only without them (§6.4), when an object write would, or when they cut a
//! data disk's growth short. Both are rebuildable, so they always yield to real data.

use super::sweep::{cache_images, remove_meta_temps};
use super::{CacheLocks, key_of, lineage, lock_for};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tracing::info;

/// After a build of `project_id` in which every target built or was reused: delete the
/// per-target caches of targets the project no longer declares (renamed, removed, or no longer
/// `builder = "dockerfile"`), so they stop being billed now rather than when their lineage ages
/// out. `live_keys` are the per-target cache keys this build's targets may use. Runs
/// inside the build job (deploy lock held), so no other build of the project holds a cache
/// lock; one that is held anyway (the sweep) is skipped. Returns how many were deleted.
pub(crate) async fn prune_orphan_layer_caches(
    dir: &Path,
    project_id: &str,
    locks: &CacheLocks,
    live_keys: &[String],
) -> usize {
    let mut pruned = 0;
    for (image, key) in layer_images(dir) {
        if live_keys.contains(&key) {
            continue;
        }
        let lock = lock_for(locks, &format!("{project_id}/{key}")).await;
        let Ok(_held) = lock.try_lock_owned() else {
            continue;
        };
        remove(&image);
        info!(project = %project_id, image = %image.display(), "layer cache of a target no longer declared deleted");
        pruned += 1;
    }
    pruned
}

/// Delete `project_id`'s per-target cache `key`, under its per-cache lock (waited for): a target
/// whose build no longer takes that cache.
pub(crate) async fn discard(deps: &super::BuildDeps, project_id: &str, key: &str) {
    let dir = deps.data_dir.join("buildcache").join(project_id);
    let image = dir.join(super::image_name(key, false));
    if std::fs::symlink_metadata(&image).is_err()
        && std::fs::symlink_metadata(lineage::meta_path(&image)).is_err()
    {
        return;
    }
    let lock = lock_for(&deps.cache_locks, &format!("{project_id}/{key}")).await;
    let _held = lock.lock_owned().await;
    remove(&image);
    info!(project = %project_id, image = %image.display(), "cache of a target that no longer takes it deleted");
}

/// Delete every layer cache of `project_id`, each under its per-cache lock — waited for, so a
/// sweep (or a build) holding one finishes with it first. Returns how many were deleted.
pub(crate) async fn drop_layer_caches(dir: &Path, project_id: &str, locks: &CacheLocks) -> usize {
    drop_each(dir, project_id, locks, true).await
}

/// Delete every layer cache of `project_id` no one holds, skipping (never waiting for) one whose
/// lock is held. A build holds it from attach through promotion — minutes; a held image may be in
/// its jail (unbilled) or, a compile cache before the seal, still at its path (billed, so a write
/// it blocks is refused, never let through) — and its promotion keeps the image only if it fits
/// the quota (`QuotaGate`), so skipping it never lets a cache outlive the shed in a quota it busts.
/// Returns how many were deleted.
pub(crate) async fn drop_idle_layer_caches(
    dir: &Path,
    project_id: &str,
    locks: &CacheLocks,
) -> usize {
    drop_each(dir, project_id, locks, false).await
}

async fn drop_each(dir: &Path, project_id: &str, locks: &CacheLocks, wait: bool) -> usize {
    let mut dropped = 0;
    for (image, key) in layer_images(dir) {
        let lock = lock_for(locks, &format!("{project_id}/{key}")).await;
        let _held = if wait {
            lock.lock_owned().await
        } else {
            let Ok(held) = lock.try_lock_owned() else {
                continue;
            };
            held
        };
        remove(&image);
        info!(project = %project_id, image = %image.display(), "layer cache dropped for the storage quota");
        dropped += 1;
    }
    dropped
}

/// The bytes `project_id`'s layer caches count toward its storage footprint: each image's and
/// each record's allocated blocks, as `jkbase_common::storage` counts every build-cache file.
pub(crate) fn layer_cache_footprint(dir: &Path) -> u64 {
    layer_images(dir)
        .into_iter()
        .flat_map(|(image, _)| [lineage::meta_path(&image), image])
        .filter_map(|p| std::fs::symlink_metadata(p).ok())
        .filter(|md| md.is_file())
        .fold(0, |acc, md| {
            acc.saturating_add(md.blocks().saturating_mul(512))
        })
}

/// Every per-target cache image (`df-*`, `cc-*`) named in `dir` (by its image or its record), with its key.
fn layer_images(dir: &Path) -> Vec<(PathBuf, String)> {
    cache_images(dir)
        .into_iter()
        .filter_map(|image| {
            let key = image.file_name()?.to_str().and_then(key_of)?.to_string();
            super::layer::is_per_target_key(&key).then_some((image, key))
        })
        .collect()
}

/// Delete a layer cache: what a cancelled run left beside it, a torn record write, the record,
/// the image. Caller holds its per-cache lock.
fn remove(image: &Path) {
    jkbase_orch::build_vm::sweep_cache_leftovers(image);
    remove_meta_temps(image);
    lineage::remove_image(image);
}

/// The server's [`jkbase_control::api::LayerCaches`]: what activation, an object write refused
/// for the storage quota, and a data disk the quota keeps from growing drop to make room.
pub struct ProjectLayerCaches {
    data_dir: PathBuf,
    locks: Arc<CacheLocks>,
}

impl ProjectLayerCaches {
    pub fn new(data_dir: PathBuf, locks: Arc<CacheLocks>) -> Self {
        Self { data_dir, locks }
    }

    fn dir(&self, project_id: &str) -> PathBuf {
        self.data_dir.join("buildcache").join(project_id)
    }
}

impl jkbase_control::api::LayerCaches for ProjectLayerCaches {
    fn footprint_bytes(&self, project_id: &str) -> u64 {
        layer_cache_footprint(&self.dir(project_id))
    }

    fn drop_all<'a>(
        &'a self,
        project_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = usize> + Send + 'a>> {
        Box::pin(
            async move { drop_layer_caches(&self.dir(project_id), project_id, &self.locks).await },
        )
    }

    fn drop_idle<'a>(
        &'a self,
        project_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = usize> + Send + 'a>> {
        Box::pin(async move {
            drop_idle_layer_caches(&self.dir(project_id), project_id, &self.locks).await
        })
    }
}

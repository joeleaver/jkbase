//! The build-cache sweep, at boot and then every [`SWEEP_INTERVAL`]: applies the attach rule
//! ([`lineage::validate`]) to every cache image at rest, so an IDLE project's cache still ages
//! out at [`lineage::MAX_LINEAGE_AGE`] and a cache left by an interrupted delete is gone before
//! anyone could attach it (design §6.2–6.3). Per-target artifact entries (`targets/`) get the
//! same treatment by their own rule (`build_cache::sweep_targets`).

use super::{BuildDeps, CacheLocks, key_of, lineage, lock_for};
use jkbase_control::store::Store;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// How often the sweep runs after boot. Well under [`lineage::MAX_LINEAGE_AGE`], so an aged
/// lineage outlives its limit by at most this.
const SWEEP_INTERVAL: Duration = Duration::from_secs(6 * 3600);

/// Sweep now (boot) and then every [`SWEEP_INTERVAL`], for the life of the process.
pub fn spawn_sweeper(deps: Arc<BuildDeps>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_INTERVAL);
        loop {
            tick.tick().await; // fires immediately on the first iteration (boot)
            let reaped = sweep(&deps.data_dir, &deps.store, &deps.cache_locks, lineage::unix_now()).await;
            if reaped > 0 {
                info!(reaped, "build caches swept (stale lineage, generation or age)");
            }
        }
    });
}

/// One pass over `{data_dir}/buildcache/*/`. Each cache is checked under its per-cache lock,
/// taken with `try_lock`: a cache a build holds is skipped (that build's attach and promotion
/// apply the same rule). Returns how many images were deleted.
pub(super) async fn sweep(data_dir: &Path, store: &Store, locks: &CacheLocks, now: u64) -> usize {
    let Ok(projects) = std::fs::read_dir(data_dir.join("buildcache")) else {
        return 0;
    };
    let mut reaped = 0;
    for project in projects.flatten() {
        if !project.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let project_id = project.file_name().to_string_lossy().into_owned();
        reaped += sweep_project_targets(&project.path(), &project_id, store, now);
        for image in cache_images(&project.path()) {
            let Some(key) = image.file_name().and_then(|n| n.to_str()).and_then(key_of) else {
                continue;
            };
            let lock = lock_for(locks, &format!("{project_id}/{key}")).await;
            let Ok(_held) = lock.try_lock_owned() else {
                continue; // a build has it
            };
            // Leftovers of runs that were cancelled mid-build, and torn `.meta` temp files.
            jkbase_orch::build_vm::sweep_cache_leftovers(&image);
            remove_meta_temps(&image);
            if !std::fs::symlink_metadata(&image).is_ok_and(|m| m.is_file()) {
                lineage::remove_image(&image); // orphan `.meta` (its image is gone)
                continue;
            }
            let generation = match store.project_generation(&project_id) {
                Ok(g) => g,
                Err(e) => {
                    warn!(project = %project_id, error = %e, "cache sweep: could not read the project generation; skipped");
                    continue;
                }
            };
            if let Err(why) = lineage::validate(&image, generation.as_deref(), now) {
                info!(project = %project_id, image = %image.display(), ?why, "build cache swept");
                lineage::remove_image(&image);
                reaped += 1;
            }
        }
    }
    reaped
}

/// After a build of `project_id` in which every target built or was reused: delete the layer
/// caches (`df-*`) of Dockerfile targets the project no longer declares (renamed, removed, or
/// no longer `builder = "dockerfile"`), so they stop being billed now rather than when their
/// lineage ages out. `live_keys` are the cache keys of this build's Dockerfile targets. Runs
/// inside the build job (deploy lock held), so no other build of the project holds a cache
/// lock; one that is held anyway (the sweep) is skipped. Returns how many were deleted.
pub(crate) async fn prune_orphan_layer_caches(
    dir: &Path,
    project_id: &str,
    locks: &CacheLocks,
    live_keys: &[String],
) -> usize {
    let mut pruned = 0;
    for image in cache_images(dir) {
        let Some(key) = image.file_name().and_then(|n| n.to_str()).and_then(key_of) else {
            continue;
        };
        if !key.starts_with(super::layer::LAYER_KEY_PREFIX) || live_keys.iter().any(|k| k == key) {
            continue;
        }
        let lock = lock_for(locks, &format!("{project_id}/{key}")).await;
        let Ok(_held) = lock.try_lock_owned() else {
            continue;
        };
        jkbase_orch::build_vm::sweep_cache_leftovers(&image);
        remove_meta_temps(&image);
        lineage::remove_image(&image);
        info!(project = %project_id, image = %image.display(), "layer cache of a target no longer declared deleted");
        pruned += 1;
    }
    pruned
}

/// Per-target entries of one project dir that no build of its current incarnation may reuse.
/// No lock: a build only ever records or reuses entries of the current generation, which this
/// keeps. A store error skips the project (its lookups fail closed meanwhile).
fn sweep_project_targets(dir: &Path, project_id: &str, store: &Store, now: u64) -> usize {
    let targets = dir.join("targets");
    if !targets.exists() {
        return 0;
    }
    match store.project_generation(project_id) {
        Ok(generation) => crate::build_cache::sweep_targets(&targets, generation.as_deref(), now),
        Err(e) => {
            warn!(project = %project_id, error = %e, "cache sweep: could not read the project generation; targets skipped");
            0
        }
    }
}

/// Every cache image named in `dir` (top level only), by its `.img` or its `.meta`.
fn cache_images(dir: &Path) -> BTreeSet<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return BTreeSet::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if name.ends_with(".img") {
                Some(dir.join(name))
            } else {
                let stem = name.strip_suffix(".meta")?;
                Some(dir.join(format!("{stem}.img")))
            }
        })
        .collect()
}

/// Remove `<image stem>.meta.tmp-*` files a crash mid-`write_meta` left.
fn remove_meta_temps(image: &Path) {
    let (Some(dir), Some(meta)) = (image.parent(), lineage::meta_path(image).file_name().map(|n| n.to_os_string())) else {
        return;
    };
    let mut prefix = meta;
    prefix.push(".tmp-");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().as_encoded_bytes().starts_with(prefix.as_encoded_bytes())
            && e.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

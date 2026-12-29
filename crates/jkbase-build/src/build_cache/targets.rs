//! The per-target artifact cache (`buildcache/<project>/targets/<tag>/<key>/`): one entry per
//! build key, an `entry.json` record beside the artifact files it lists.
//!
//! P0-BC-1 (as for the warm cache images, `build_orchestrator::warm_cache::lineage`): an entry is
//! reused only by the project INCARNATION that built it. Its record names the project
//! generation (`Store::project_generation`) it was stored under, and a lookup by any other
//! generation — or of a record with none — is a miss that deletes the entry. A slug that is
//! deleted and re-registered by another tenant gets a fresh generation, so it can never be
//! handed the old tenant's artifact even when teardown's best-effort purge of
//! `buildcache/<project>` failed: the fetch phase runs tenant code, so an artifact is NOT a pure
//! function of its key, and "identical inputs" is no licence to cross an incarnation.

use super::{BUILD_KEY_VERSION, DigestMemo, file_sha256, hex};
use anyhow::{Context, Result};
use jkbase_control::api::DeployLockWitness;
use jkbase_control::store::Store;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use tracing::{error, warn};

/// Cache entries kept per target (the live build plus the one before it).
const KEEP_ENTRIES_PER_TARGET: usize = 2;

/// How long an entry may be reused, counted from when it was STORED (a reuse doesn't extend
/// it). Some inputs aren't in the key because they aren't in the tree: an unpinned Dockerfile
/// `FROM`, a floating dependency range resolved at fetch time. A max age means a project that
/// keeps deploying still re-resolves them regularly, instead of riding one artifact
/// indefinitely.
pub(crate) const MAX_ENTRY_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// A cached artifact's metadata; the files sit beside it in the entry dir.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct CacheEntry {
    pub version: u32,
    pub key: String,
    pub artifact: CachedArtifact,
    /// `file name in the entry dir → sha256 hex`, verified before reuse.
    pub files: BTreeMap<String, String>,
    /// Tree digest with the hinted paths (a sibling site's committed content, jkbase.toml)
    /// ignored. Never part of the key — it exists so a MISS can tell the tenant whether
    /// excluding those paths would have made this deploy a reuse. See `would_have_reused`.
    #[serde(default)]
    pub hint_free_tree: Option<String>,
    /// The project generation the entry was stored under. `None` only in a record from before
    /// generations (never reused).
    #[serde(default)]
    pub generation: Option<String>,
    /// Unix seconds when the entry was stored: its age for [`MAX_ENTRY_AGE`]. (The dir's mtime
    /// is bumped by every reuse, for prune order, so it can't stand in for this.)
    #[serde(default)]
    pub stored_at: Option<u64>,
}

impl CacheEntry {
    /// Whether this record may stand in for a build of `generation` at `now`. A `stored_at` in
    /// the future (clock stepped back) is aged, never forever-young.
    fn current(&self, generation: &str, now: u64) -> bool {
        self.version == BUILD_KEY_VERSION
            && self.generation.as_deref() == Some(generation)
            && self
                .stored_at
                .and_then(|t| now.checked_sub(t))
                .is_some_and(|age| age <= MAX_ENTRY_AGE.as_secs())
    }
}

/// What a reuse needs to re-create the target's staged output exactly as its build did,
/// with the CURRENT jkbase.toml applied on top (port, health check, volumes, command).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum CachedArtifact {
    /// A layered server: its app erofs layer (`app.erofs`) + the build-derived launch fields.
    Server {
        app_file: String,
        app_digest: String,
        cmd: Vec<String>,
        env: HashMap<String, String>,
        working_dir: String,
        resolved_language: Option<String>,
    },
    /// A built static site: the flat tarball its build exported (`static.tar.gz`).
    Static,
    /// A function: `function.wasm` (+ `function.cwasm` when precompiled).
    Function,
}

/// The cache of one target of one project INCARNATION (its generation).
pub(crate) struct TargetCache {
    dir: PathBuf,
    generation: String,
}

impl TargetCache {
    /// `tag` is the orchestrator's `<kind>-<sanitized name>`; `generation` the project's
    /// current one, read by the build that will use this cache.
    pub(crate) fn new(data_dir: &Path, project_id: &str, tag: &str, generation: &str) -> Self {
        Self {
            dir: data_dir.join("buildcache").join(project_id).join("targets").join(tag),
            generation: generation.to_string(),
        }
    }

    /// The cache for a build of `project_id` starting now, or `None` — no reuse AND no record —
    /// when the project is gone or the store can't say which incarnation this is (fail closed).
    pub(crate) fn open(store: &Store, data_dir: &Path, project_id: &str, tag: &str) -> Option<Self> {
        match store.project_generation(project_id) {
            Ok(Some(g)) => Some(Self::new(data_dir, project_id, tag, &g)),
            Ok(None) => {
                warn!(project = %project_id, "project gone at build start; no per-target reuse");
                None
            }
            Err(e) => {
                warn!(project = %project_id, error = %e,
                      "could not read the project generation; no per-target reuse");
                None
            }
        }
    }

    /// Whether this build may still record its artifact: it runs under the project's deploy
    /// lock (P0-BC-2) and the project is still the incarnation the cache was opened for. Both
    /// hold by construction (a delete takes that lock); checked so a refactor fails cold.
    pub(crate) fn may_record(&self, store: &Store, project_id: &str, lock: &DeployLockWitness) -> bool {
        if !lock.is_held() {
            error!(project = %project_id, "per-target record attempted outside the deploy lock; not recorded");
            return false;
        }
        match store.project_generation(project_id) {
            Ok(Some(g)) if g == self.generation => true,
            Ok(_) => {
                warn!(project = %project_id, "project deleted or recreated during the build; not recorded");
                false
            }
            Err(e) => {
                warn!(project = %project_id, error = %e, "could not re-read the project generation; not recorded");
                false
            }
        }
    }

    /// The verified entry for `key`, or `None` (absent, unreadable, a different format or key,
    /// or any file failing its recorded sha256 — a miss, never an error). An entry of another
    /// generation, from before generations, or past [`MAX_ENTRY_AGE`] is also deleted.
    pub(crate) fn lookup(&self, key: &str) -> Option<(CacheEntry, PathBuf)> {
        let dir = self.dir.join(key);
        let entry: CacheEntry = serde_json::from_slice(&std::fs::read(dir.join("entry.json")).ok()?).ok()?;
        if entry.key != key {
            return None;
        }
        if !entry.current(&self.generation, unix_now()) {
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }
        for (file, want) in &entry.files {
            if !safe_entry_file(file) {
                return None;
            }
            let md = std::fs::symlink_metadata(dir.join(file)).ok()?;
            if !md.is_file() {
                return None;
            }
            let got = hex(&file_sha256(&dir.join(file), &md, &DigestMemo::default()).ok()?);
            if &got != want {
                warn!(dir = %dir.display(), file, "build cache entry failed verification; rebuilding");
                return None;
            }
        }
        // Mark it used: prune keeps the most recently written entries, and an entry that is
        // still being reused must not be evicted by two newer keys.
        let _ = std::fs::File::open(dir.join("entry.json")).and_then(|f| f.set_times(
            std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()),
        ));
        Some((entry, dir))
    }

    /// Whether some entry of this target was built from the same input EXCEPT for the hinted
    /// paths — i.e. those paths are the only reason this build isn't a reuse. Only this
    /// incarnation's entries count: another's would be an oracle on its source.
    pub(crate) fn would_have_reused(&self, hint_free_tree: &str) -> bool {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return false;
        };
        let now = unix_now();
        entries.flatten().any(|e| {
            std::fs::read(e.path().join("entry.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<CacheEntry>(&b).ok())
                .is_some_and(|entry| {
                    entry.current(&self.generation, now) && entry.hint_free_tree.as_deref() == Some(hint_free_tree)
                })
        })
    }

    /// Record `artifact` under `key`, hard-linking `files` (`name → source path`) into
    /// the entry. Written to a temp dir and renamed into place, then older entries are pruned.
    pub(crate) fn store(
        &self,
        key: &str,
        artifact: CachedArtifact,
        files: &[(&str, &Path)],
        build_id: u64,
        hint_free_tree: Option<String>,
    ) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join(format!(".tmp-{key}-{build_id}"));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)?;
        let mut hashes = BTreeMap::new();
        for (name, src) in files {
            debug_assert!(safe_entry_file(name));
            let dst = tmp.join(name);
            // Linked, never copied: a copy would be a tenant-sized host write past the build's
            // disk reservation. A file that can't be linked leaves this build unrecorded.
            std::fs::hard_link(src, &dst).with_context(|| format!("link {} into build cache", src.display()))?;
            let md = std::fs::metadata(&dst)?;
            hashes.insert(name.to_string(), hex(&file_sha256(&dst, &md, &DigestMemo::default())?));
        }
        let entry = CacheEntry {
            version: BUILD_KEY_VERSION,
            key: key.to_string(),
            artifact,
            files: hashes,
            hint_free_tree,
            generation: Some(self.generation.clone()),
            stored_at: Some(unix_now()),
        };
        std::fs::write(tmp.join("entry.json"), serde_json::to_vec_pretty(&entry)?)?;
        let final_dir = self.dir.join(key);
        let _ = std::fs::remove_dir_all(&final_dir);
        std::fs::rename(&tmp, &final_dir)?;
        self.prune(key);
        Ok(())
    }

    /// Keep the `KEEP_ENTRIES_PER_TARGET` most recently written entries (always `current`), and
    /// reap abandoned temp dirs.
    fn prune(&self, current: &str) {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return };
        let mut entries: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for e in rd.flatten() {
            let path = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(".tmp-") {
                let _ = std::fs::remove_dir_all(&path);
                continue;
            }
            if name == current {
                continue;
            }
            let mtime = std::fs::metadata(path.join("entry.json"))
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            entries.push((mtime, path));
        }
        entries.sort_by_key(|e| std::cmp::Reverse(e.0));
        for (_, path) in entries.into_iter().skip(KEEP_ENTRIES_PER_TARGET.saturating_sub(1)) {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Drop cache dirs for targets this project no longer has (renamed or removed): nothing will
/// ever look them up again, and once their deployments are pruned they are pure storage.
pub(crate) fn prune_orphan_targets(data_dir: &Path, project_id: &str, live_tags: &[String]) {
    let root = data_dir.join("buildcache").join(project_id).join("targets");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !live_tags.contains(&name) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// The at-rest half of the lookup rule, for the periodic build-cache sweep: under a project's
/// `targets/` dir, delete every entry a lookup by `generation` (`None` = the project is gone →
/// everything) would refuse — foreign, pre-generation, aged or unreadable records. In-progress
/// `.tmp-*` stores are left to their own target's prune. Returns how many entries went.
pub(crate) fn sweep_targets(targets: &Path, generation: Option<&str>, now: u64) -> usize {
    let Some(generation) = generation else {
        let n = std::fs::read_dir(targets).map(|rd| rd.count()).unwrap_or(0);
        let _ = std::fs::remove_dir_all(targets);
        return n;
    };
    let mut reaped = 0;
    let Ok(tags) = std::fs::read_dir(targets) else {
        return 0;
    };
    for tag in tags.flatten() {
        let Ok(entries) = std::fs::read_dir(tag.path()) else {
            continue;
        };
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(".tmp-") {
                continue;
            }
            let keep = std::fs::read(e.path().join("entry.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<CacheEntry>(&b).ok())
                .is_some_and(|entry| entry.current(generation, now));
            if !keep {
                let _ = std::fs::remove_dir_all(e.path());
                reaped += 1;
            }
        }
    }
    reaped
}

/// Entry file names are fixed by the host; refuse anything else a corrupted entry might name.
fn safe_entry_file(name: &str) -> bool {
    matches!(name, "app.erofs" | "static.tar.gz" | "function.wasm" | "function.cwasm")
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;

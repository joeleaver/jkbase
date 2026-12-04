//! Where a Dockerfile build's container store lives, and how the persistent one is kept
//! (design §6.1, §6.4).
//!
//! When the cache drive is really mounted, the store is `/cache/containers/storage`: the host
//! captures the drive at the seal, so the next build of the target starts with this one's pulled
//! base images and `--layers` step cache. Otherwise (no drive, or the tmpfs fallback, which
//! would put multi-GiB storage in guest RAM) it is on scratch and dies with the VM.
//!
//! The persistent store is only ever the tenant's own (one image per project and target), so
//! everything here defends the tenant against a store that went bad, never another tenant: the
//! host never reads it. Before the build it is probed, its leftover working containers dropped,
//! and garbage-collected; past [`WIPE_AT`] full, or on any storage error, it is wiped and the
//! build runs cold. A wipe that fails moves the store to scratch for this build and forfeits the
//! cache drive ([`Store::forfeited`]): the half-wiped store on it must not be captured.
//!
//! **Only the store persists.** `RUN --mount=type=cache` targets live in buildah's cache dir
//! under `TMPDIR`, which is on scratch ([`Buildah`]), so they start empty in every build: what a
//! later build reuses is the step images, not a package manager's cache mount.
//!
//! **Garbage collection keeps the last [`KEEP_BUILDS`] builds.** A plain `buildah rmi --prune`
//! deletes every untagged image, which with `--layers` is every intermediate step, and in a
//! multi-stage build the whole non-final stage chain (the deps stage the cache exists for).
//! `--save-stages` doesn't tag them either. So after every build, success or failure, each
//! step image buildah reported (`--> <id>`) is tagged `localhost/jkbuild-keep:<seq>-<i>`; GC
//! removes the tags of all but the newest [`KEEP_BUILDS`] seqs, then prunes. Pulled base images
//! keep their own tags and are bounded by the wipe threshold. A `RUN` step can print a forged
//! `-->` line; that only pins (or fails to pin) images in its own store, so tagging is
//! best-effort.

use super::buildah::{Buildah, combined, failure};
use super::supervise::{self, Run};
use crate::buildpack::BuildContext;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Instant;

/// The container store, under the cache drive's mountpoint.
const CACHE_STORE: &str = "containers/storage";
/// What a wipe deletes, under the cache drive's mountpoint: the store and anything buildah
/// left beside it.
const CACHE_CONTAINERS: &str = "containers";
/// The file (under scratch) where fetch records the store it used, so compile opens the same.
const ROOT_RECORD: &str = "containers/storage-root";
/// The repository the per-build keep tags are made in.
const KEEP_REPO: &str = "localhost/jkbuild-keep";
/// How many builds' step images GC keeps.
pub(super) const KEEP_BUILDS: usize = 2;
/// Fraction of the cache filesystem in use, after GC, past which the store is wiped.
pub(super) const WIPE_AT: (u64, u64) = (3, 4);
/// Most step images one build tags (a forged flood of `-->` lines stops here).
const MAX_KEEP_TAGS: usize = 1024;

/// The container store a build uses.
pub(super) struct Store {
    pub buildah: Buildah,
    /// On the cache drive (persists) rather than scratch.
    pub cached: bool,
    /// The seq this build's keep tags take.
    next_seq: u64,
    /// A wipe of the persistent store failed, so the cache drive holds a half-wiped store: the
    /// seal must not report the drive synced, and the host then keeps none of it.
    pub forfeited: bool,
}

impl Store {
    fn new(buildah: Buildah, cached: bool, next_seq: u64) -> Self {
        Store {
            buildah,
            cached,
            next_seq,
            forfeited: false,
        }
    }
}

/// The scratch drive's build dir: the parent of the layers dir.
pub(super) fn scratch_of<'a>(ctx: &'a BuildContext) -> &'a Path {
    ctx.layers_dir.parent().unwrap_or(ctx.layers_dir)
}

/// Where the store goes: on the cache drive only when it is really mounted. Pure.
pub(super) fn store_root(cache_dir: &Path, scratch: &Path, cache_mounted: bool) -> PathBuf {
    if cache_mounted {
        cache_dir.join(CACHE_STORE)
    } else {
        scratch.join(CACHE_STORE)
    }
}

/// Open the store for the fetch phase: pick it, and when it persists, make it fit to build in.
pub(super) fn open_for_fetch(ctx: &BuildContext) -> Store {
    open(ctx, crate::cache_drive::cache_drive_mounted(), prepare)
}

/// [`open_for_fetch`] with the mount check's answer and the persistent store's preparation
/// passed in, for tests.
pub(super) fn open(
    ctx: &BuildContext,
    cache_mounted: bool,
    prepare: impl FnOnce(Buildah, &Path, &Path) -> Store,
) -> Store {
    let scratch = scratch_of(ctx);
    let buildah = Buildah::new(store_root(ctx.cache_dir, scratch, cache_mounted), scratch);
    let store = if cache_mounted {
        prepare(buildah, ctx.cache_dir, scratch)
    } else {
        Store::new(buildah, false, 1)
    };
    record_root(scratch, &store.buildah.root);
    store
}

/// The store fetch used, for the compile phase (offline: nothing here may need a rebuild).
pub(super) fn open_for_compile(ctx: &BuildContext) -> Result<Buildah> {
    let scratch = scratch_of(ctx);
    let root = std::fs::read_to_string(scratch.join(ROOT_RECORD))
        .context("reading the container store the fetch phase used")?;
    Ok(Buildah::new(PathBuf::from(root), scratch))
}

fn record_root(scratch: &Path, root: &Path) {
    let path = scratch.join(ROOT_RECORD);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, root.as_os_str().as_encoded_bytes()) {
        eprintln!("jkbuild: recording the container store failed: {e}");
    }
}

/// Probe the persistent store, drop leftover working containers, GC it, and wipe it when any
/// of that fails or it is still past [`WIPE_AT`].
fn prepare(buildah: Buildah, cache_dir: &Path, scratch: &Path) -> Store {
    let healthy = buildah.capture("buildah images", ["images", "-a", "--quiet"]).is_ok()
        // A build interrupted mid-step leaves its working container (S3); committed layers stay.
        && buildah.run("buildah rm --all", ["rm", "--all"]).is_ok();
    if !healthy {
        eprintln!("jkbuild: the cached container store is unusable; building cold");
        return wipe(buildah, cache_dir, scratch);
    }
    let next_seq = match gc(&buildah) {
        Ok(next_seq) => next_seq,
        Err(e) => {
            eprintln!("jkbuild: container store GC failed ({e:#}); building cold");
            return wipe(buildah, cache_dir, scratch);
        }
    };
    if fill(cache_dir).is_some_and(|(blocks, free)| over_wipe_threshold(blocks, free)) {
        eprintln!(
            "jkbuild: the cached container store is over 75% of its drive after GC; building cold"
        );
        return wipe(buildah, cache_dir, scratch);
    }
    Store::new(buildah, true, next_seq)
}

/// Remove keep tags older than the last [`KEEP_BUILDS`] builds, then every image nothing
/// references. Returns the seq the coming build tags with.
fn gc(buildah: &Buildah) -> Result<u64> {
    let listing = buildah.capture(
        "buildah images",
        ["images", "-a", "--format", "{{.Name}}:{{.Tag}}"],
    )?;
    let plan = plan_gc(&listing);
    for tag in &plan.stale {
        buildah.run("buildah rmi", ["rmi", tag.as_str()])?;
    }
    buildah.run("buildah rmi --prune", ["rmi", "--prune"])?;
    Ok(plan.next_seq)
}

/// Delete the persistent store and start a cold one in its place; if it can't be deleted
/// (a `RUN` step can leave files no one may unlink), use scratch for this build and forfeit the
/// cache drive, which still holds what the wipe left.
fn wipe(buildah: Buildah, cache_dir: &Path, scratch: &Path) -> Store {
    let containers = cache_dir.join(CACHE_CONTAINERS);
    match std::fs::remove_dir_all(&containers) {
        Ok(()) => Store::new(buildah, true, 1),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Store::new(buildah, true, 1),
        Err(e) => {
            eprintln!(
                "jkbuild: wiping {} failed ({e}); container store on scratch, and the cache \
                 drive is not kept",
                containers.display()
            );
            let root = store_root(cache_dir, scratch, false);
            record_root(scratch, &root);
            Store {
                forfeited: true,
                ..Store::new(Buildah::new(root, scratch), false, 1)
            }
        }
    }
}

/// How one attempt at an online build ended.
pub(super) enum Attempt {
    Built,
    /// The command `what` failed with `out`: maybe a broken store, which a cold retry fixes.
    Failed {
        what: String,
        out: Output,
    },
}

/// Run a build (`build` makes the command for a store), keep its step images, and when a
/// persistent store fails with a storage error, wipe it and run the build once more cold.
/// `store` is left as the store the build last ran in.
pub(super) fn build_with_recovery(
    store: &mut Store,
    ctx: &BuildContext,
    build: impl Fn(&Buildah) -> Command,
) -> Result<()> {
    with_recovery(store, ctx, |store| {
        let run = run_kept(store, "buildah build", build(&store.buildah), None)?;
        Ok(if run.output.status.success() {
            Attempt::Built
        } else {
            Attempt::Failed {
                what: "buildah build".into(),
                out: run.output,
            }
        })
    })
}

/// Run `attempt` (an online build of one or more commands); when it fails in a persistent
/// store with a storage error, wipe the store and run it once more cold. An `Err` from
/// `attempt` (a deadline, say) is final. `store` is left as the store it last ran in.
pub(super) fn with_recovery(
    store: &mut Store,
    ctx: &BuildContext,
    mut attempt: impl FnMut(&Store) -> Result<Attempt>,
) -> Result<()> {
    let (what, out) = match attempt(store)? {
        Attempt::Built => return Ok(()),
        Attempt::Failed { what, out } => (what, out),
    };
    if !(store.cached && is_storage_error(&combined(&out), &store.buildah.root)) {
        return Err(failure(&what, &out));
    }
    eprintln!(
        "jkbuild: buildah reported a storage error; wiping the cached store and building cold"
    );
    let scratch = scratch_of(ctx);
    *store = wipe(store.buildah.clone(), ctx.cache_dir, scratch);
    match attempt(store)? {
        Attempt::Built => Ok(()),
        Attempt::Failed { what, out } => Err(failure(
            &format!("{what} (cold, after a storage error)"),
            &out,
        )),
    }
}

/// Run a `buildah build` supervised (stopped at `until`, its process tree killed), and keep
/// the step images it reported when the store persists.
pub(super) fn run_kept(
    store: &Store,
    what: &str,
    cmd: Command,
    until: Option<Instant>,
) -> Result<Run> {
    let run = supervise::run(what, cmd, until)?;
    if store.cached {
        keep(store, &combined(&run.output));
    }
    Ok(run)
}

/// Tag each step image a build reported so the next [`KEEP_BUILDS`] builds' GC keeps it.
/// Best-effort: a tag that fails (an id that was forged, or is gone) is skipped.
fn keep(store: &Store, build_output: &str) {
    for (i, id) in step_image_ids(build_output).iter().enumerate() {
        let tag = keep_tag(store.next_seq, i + 1);
        if store
            .buildah
            .run("buildah tag", ["tag", id.as_str(), tag.as_str()])
            .is_err()
        {
            eprintln!("jkbuild: could not keep step image {id}");
        }
    }
}

/// The cache filesystem's (total, free) blocks, or `None` if it can't be read.
fn fill(cache_dir: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(cache_dir.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((st.f_blocks as u64, st.f_bfree as u64))
}

/// Whether a filesystem of `blocks` with `free` unused is past [`WIPE_AT`] in use. Pure.
pub(super) fn over_wipe_threshold(blocks: u64, free: u64) -> bool {
    let used = blocks.saturating_sub(free) as u128;
    used * WIPE_AT.1 as u128 > blocks as u128 * WIPE_AT.0 as u128
}

/// The keep tag of a build's `i`th step image.
pub(super) fn keep_tag(seq: u64, i: usize) -> String {
    format!("{KEEP_REPO}:{seq}-{i}")
}

/// What GC removes, and the seq the next build tags with.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct GcPlan {
    /// Keep tags of builds older than the last [`KEEP_BUILDS`].
    pub stale: Vec<String>,
    pub next_seq: u64,
}

/// Plan GC from a `buildah images -a --format '{{.Name}}:{{.Tag}}'` listing. Pure.
pub(super) fn plan_gc(listing: &str) -> GcPlan {
    let tags: Vec<(u64, &str)> = listing
        .lines()
        .map(str::trim)
        .filter_map(|name| Some((keep_seq(name)?, name)))
        .collect();
    let mut seqs: Vec<u64> = tags.iter().map(|(s, _)| *s).collect();
    seqs.sort_unstable_by(|a, b| b.cmp(a));
    seqs.dedup();
    let kept = &seqs[..seqs.len().min(KEEP_BUILDS)];
    let mut stale: Vec<String> = tags
        .iter()
        .filter(|(s, _)| !kept.contains(s))
        .map(|(_, name)| name.to_string())
        .collect();
    stale.sort();
    stale.dedup();
    GcPlan {
        stale,
        next_seq: seqs.first().map_or(1, |s| s.saturating_add(1)),
    }
}

/// The build seq of a keep tag (`localhost/jkbuild-keep:<seq>-<i>`), or `None` for any other
/// name.
fn keep_seq(name: &str) -> Option<u64> {
    let rest = name.strip_prefix(KEEP_REPO)?.strip_prefix(':')?;
    let (seq, i) = rest.split_once('-')?;
    i.parse::<u64>().ok()?;
    seq.parse().ok()
}

/// The step image ids a `buildah build --layers` reported (`--> <id>` and
/// `--> Using cache <id>` lines), in order, once each (by their 12-hex short form). buildah
/// prints its line wherever the output stands, so after a `RUN` step whose output didn't end
/// in a newline the arrow is glued to that output (`done--> <id>`): the line's LAST arrow
/// counts, and what follows it must be exactly an id or `Using cache <id>`. Pure.
pub(super) fn step_image_ids(build_output: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    build_output
        .lines()
        .filter_map(|l| l.rfind("--> ").map(|at| &l[at + 4..]))
        .filter_map(|rest| {
            let rest = rest.trim_end();
            let id = rest.strip_prefix("Using cache ").unwrap_or(rest);
            is_image_id(id).then_some(id)
        })
        .filter(|id| seen.insert(id[..12].to_string()))
        .take(MAX_KEEP_TAGS)
        .map(str::to_string)
        .collect()
}

/// A full or short image id: 12 to 64 lowercase hex digits.
fn is_image_id(id: &str) -> bool {
    (12..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Whether a failed build's output says the container store is broken, rather than the
/// Dockerfile or a `RUN` step failed. Only buildah's own `Error:` lines count, and only when they
/// name a lookup the store should have answered, or a path in the store that no Dockerfile can
/// name: its link dir or its layer/image/container records, or the overlay mount of a container
/// whose lower layers are gone. Not merely a path under the root — a container's merged rootfs
/// is there too, so `COPY --from=deps /missing` or a `--mount=type=bind,from=…` with a missing
/// source would read as a broken store and throw the whole cache away. A tenant's `RUN` can
/// still forge such a line; that only wipes and rebuilds its own cache. The Dockerfile
/// instruction an error quotes is ignored ([`without_step_text`]). Pure.
pub(super) fn is_storage_error(build_output: &str, root: &Path) -> bool {
    const MARKERS: [&str; 5] = [
        "layer not known",
        "image not known",
        "locating item named",
        "identifier is not a",
        "does not exist in the store",
    ];
    let root = root.to_string_lossy();
    build_output
        .lines()
        .filter(|l| l.starts_with("Error: ") && !l.contains("while running runtime"))
        .map(without_step_text)
        .any(|l| MARKERS.iter().any(|m| l.contains(m)) || names_store_internals(l, &root))
}

/// An `Error:` line without the Dockerfile instruction it quotes (`building at STEP "<the
/// tenant's text>": <cause>`), so nothing the tenant wrote in the Dockerfile is read as buildah's
/// own words.
fn without_step_text(line: &str) -> &str {
    const STEP: &str = "building at STEP \"";
    match line.find(STEP) {
        Some(at) => {
            let step = &line[at + STEP.len()..];
            step.find("\": ").map_or("", |end| &step[end + 3..])
        }
        None => line,
    }
}

/// Whether `line` names one of the store's own records under `root` (see [`is_storage_error`]).
/// `root` counts only where a path starts (not inside a longer path, such as a tenant path that
/// spells the root out under a container's merged rootfs).
fn names_store_internals(line: &str, root: &str) -> bool {
    /// Under the root: the overlay driver's short-link dir and its layer, image and container
    /// records. buildah reads them; a Dockerfile can't name them.
    const INTERNALS: [&str; 4] = [
        "/overlay/l/",
        "/overlay-layers/",
        "/overlay-images/",
        "/overlay-containers/",
    ];
    /// The overlay mount of a container, failing because a lower layer it lists is gone.
    const MOUNT: &str = "creating overlay mount to ";
    const MISSING: &str = "no such file or directory";
    if root.is_empty() {
        return false;
    }
    line.match_indices(root).any(|(at, _)| {
        let starts_path = line[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_alphanumeric() || "/._-".contains(c)));
        let rest = &line[at + root.len()..];
        starts_path
            && (INTERNALS.iter().any(|i| rest.starts_with(i))
                || (line[..at].ends_with(MOUNT) && rest.starts_with('/') && line.contains(MISSING)))
    })
}

#[cfg(test)]
#[path = "storage_tests.rs"]
mod tests;

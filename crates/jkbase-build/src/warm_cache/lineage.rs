//! The lineage record beside every build cache image: `<image stem>.meta`, host-written and
//! host-read JSON (design §6.1–6.3). It ties an image to ONE incarnation of its project and
//! bounds how long a lineage lives, without the host ever reading the image itself (P0-3: an
//! image is guest-written bytes; the host copies, moves, fsyncs and deletes it, nothing else).
//!
//! P0-BC-1: an image is used only with a `.meta` that parses, names the project's CURRENT
//! generation, and started its lineage under [`MAX_LINEAGE_AGE`] ago. Anything else — no meta, a
//! torn one, another incarnation's, an old one — deletes the image and the build starts cold.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Max age of a cache LINEAGE, from the empty image it started as. Matches
/// `build_cache::MAX_ENTRY_AGE`: a project that builds daily still gets a cold rebuild at least
/// weekly, so a one-off compromise planted in its cache by a bad dependency can't outlive it
/// (design §6.3).
pub(crate) const MAX_LINEAGE_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// Larger than any real record; a bigger file is not ours.
const MAX_META_BYTES: u64 = 4096;

/// What a `.meta` records. Unknown fields are ignored and absent optional ones default, so the
/// record can grow (the layer cache adds the toolchain digest and extent hash, §6.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CacheMeta {
    /// The project generation (`Store::project_generation`) the lineage belongs to.
    pub generation: String,
    /// Unix seconds when this lineage's image was created EMPTY. Copied forward unchanged by
    /// every promotion — an image's mtime resets on each, so it can't stand in for this.
    pub cold_since: u64,
    /// Digest of the toolchain image the cache was built with (layer cache only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain_digest: Option<String>,
    /// sha256 over the image's allocated extents, as promoted (layer cache only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extent_hash: Option<String>,
}

impl CacheMeta {
    /// A new lineage: an image just created empty for `generation`.
    pub(crate) fn fresh(generation: &str, now: u64) -> Self {
        Self {
            generation: generation.to_string(),
            cold_since: now,
            toolchain_digest: None,
            extent_hash: None,
        }
    }
}

/// Why an image may not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stale {
    /// No `.meta` (never promoted under this scheme, or a crash mid-promotion).
    MissingMeta,
    /// A `.meta` that doesn't parse (or isn't a small regular file).
    Unreadable,
    /// The project is gone, or this is another incarnation's cache.
    OtherGeneration,
    /// The lineage is older than [`MAX_LINEAGE_AGE`].
    Aged,
    /// Layer cache: not the size layer caches are made at (the constant changed).
    Resized,
    /// Layer cache: built under another toolchain image (buildah's storage format is tied to
    /// its version), or with no toolchain recorded.
    ToolchainChanged,
    /// Layer cache: allocated past `layer::ROTATE_AT` of its logical size (guest frees never
    /// reach the host), so it is rotated.
    Rotate,
    /// Layer cache: its allocated extents no longer hash to what promotion recorded.
    ExtentMismatch,
}

/// The `.meta` path of `image`: `rust.sealcap.img` → `rust.sealcap.meta`.
pub(crate) fn meta_path(image: &Path) -> PathBuf {
    image.with_extension("meta")
}

/// The rule, pure: may an image whose `.meta` holds `meta` be used by a build of a project whose
/// current generation is `generation` (`None` = the project is gone), at `now`? A `cold_since` in
/// the future (clock stepped back) is treated as aged — never as forever-young.
pub(crate) fn check(meta: Option<&[u8]>, generation: Option<&str>, now: u64) -> Result<CacheMeta, Stale> {
    let meta = meta.ok_or(Stale::MissingMeta)?;
    let meta: CacheMeta = serde_json::from_slice(meta).map_err(|_| Stale::Unreadable)?;
    match generation {
        Some(g) if g == meta.generation => {}
        _ => return Err(Stale::OtherGeneration),
    }
    match now.checked_sub(meta.cold_since) {
        Some(age) if age <= MAX_LINEAGE_AGE.as_secs() => Ok(meta),
        _ => Err(Stale::Aged),
    }
}

/// Read `image`'s `.meta`: `None` if absent; an empty buffer (→ [`Stale::Unreadable`]) if it is
/// not a small regular file.
pub(crate) fn read_meta(image: &Path) -> Option<Vec<u8>> {
    let path = meta_path(image);
    let md = std::fs::symlink_metadata(&path).ok()?;
    if !md.is_file() || md.len() > MAX_META_BYTES {
        return Some(Vec::new());
    }
    Some(std::fs::read(&path).unwrap_or_default())
}

/// Validate `image` for a build of `generation` at `now` — the attach-time and sweep-time check.
pub(crate) fn validate(image: &Path, generation: Option<&str>, now: u64) -> Result<CacheMeta, Stale> {
    check(read_meta(image).as_deref(), generation, now)
}

/// Write `image`'s `.meta` durably and atomically: temp file, fsync, rename, fsync the dir. A
/// crash leaves the old record, the new one, or none — never a torn one that parses.
pub(crate) fn write_meta(image: &Path, meta: &CacheMeta) -> std::io::Result<()> {
    let path = meta_path(image);
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp-{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    let body = serde_json::to_vec(meta).map_err(std::io::Error::other)?;
    let write = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&body)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        sync_parent(&path)
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write
}

/// Remove `image`'s `.meta` durably (absent is fine).
pub(crate) fn remove_meta(image: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(meta_path(image)) {
        Ok(()) => sync_parent(image),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Delete an image and its `.meta` (either may be absent).
pub(crate) fn remove_image(image: &Path) {
    let _ = std::fs::remove_file(image);
    let _ = std::fs::remove_file(meta_path(image));
}

/// fsync the directory holding `path`, so a rename or unlink in it is durable.
pub(crate) fn sync_parent(path: &Path) -> std::io::Result<()> {
    match path.parent() {
        Some(dir) => std::fs::File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

/// Unix seconds now.
pub(crate) fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

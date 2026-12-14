//! The Dockerfile layer cache's extra rules (design §6.1–6.4), on top of the lineage every
//! build cache has: one image per `(project, target)`, `df-{target tag}.sealcap.img`, holding
//! buildah's container storage as captured at the seal.
//!
//! The host never mounts or parses it (P0-3). What it checks is about the FILE: its length, its
//! allocated blocks, a hash of its raw allocated extents, and the toolchain it was built with —
//! each recorded in `.meta` at promotion and checked again before the next build attaches it.
//! Any mismatch deletes the image and the build runs cold.
//!
//! - **Toolchain:** buildah's storage format is tied to its version, so an image built under
//!   another `dockerfile.ext4` (another digest) is dropped.
//! - **Extent hash:** sha256 over the allocated extents (`SEEK_DATA`/`SEEK_HOLE`) and their
//!   offsets, so holes cost nothing. Defends against host-side corruption at rest (bit rot, a
//!   botched restore); the guest can't touch the file between promotion and attach.
//! - **Rotation:** Firecracker's virtio-block passes no discards (S4), so blocks the guest frees
//!   stay allocated on the host, and billed. An image allocated past [`ROTATE_AT`] of its logical
//!   size is deleted at the next build.
//! - **Quota:** a capture that would put the project over its storage quota isn't kept
//!   ([`QuotaGate`]); the build itself still succeeds.

use super::lineage::{CacheMeta, Stale};
use sha2::{Digest, Sha256};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Logical size of a Dockerfile layer-cache image (sparse; billed by allocated blocks). The
/// same number sizes the image at creation, and so the VM's `RLIMIT_FSIZE` and the build-disk
/// admission, which both read the attached image's own length.
pub(crate) const DOCKERFILE_CACHE_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Allocated share of the logical size past which an image is rotated: numerator, denominator.
pub(crate) const ROTATE_AT: (u64, u64) = (3, 4);

/// The cache key of a Dockerfile target's layer cache. Never a language key: those are
/// refused a warm cache if they start with this prefix (`dockerfile::warm_cache_language`).
pub(crate) const LAYER_KEY_PREFIX: &str = "df-";

/// The cache key prefix of a Rust target's compile cache (`cc-{target tag}`,
/// `rust-compile-cache-design.md` §2.3): reserved like [`LAYER_KEY_PREFIX`], held to the same
/// rules (a [`LayerPolicy`]), and shed with the layer caches.
pub(crate) const COMPILE_KEY_PREFIX: &str = "cc-";

/// Whether `key` names a rebuildable per-target cache (a layer or compile cache): never a
/// language's warm cache, and what activation, the quota and orphan pruning may delete.
pub(crate) fn is_per_target_key(key: &str) -> bool {
    key.starts_with(LAYER_KEY_PREFIX) || key.starts_with(COMPILE_KEY_PREFIX)
}

/// What a layer cache is checked against at attach and recorded with at promotion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LayerPolicy {
    /// Digest of the toolchain image this build runs (`sha256:…`). `None` (it couldn't be
    /// hashed) attaches nothing and promotes nothing: the image could never be checked.
    pub toolchain_digest: Option<String>,
}

/// The attach-time check, after the lineage one: may the image at `image`, recorded by `meta`,
/// be attached to a build running `policy`, as an image of `size_bytes`?
pub(crate) fn validate(
    image: &Path,
    meta: &CacheMeta,
    policy: &LayerPolicy,
    size_bytes: u64,
) -> Result<(), Stale> {
    let md = std::fs::symlink_metadata(image).map_err(|_| Stale::Unreadable)?;
    check_file(meta, policy, size_bytes, md.len(), allocated_bytes(&md))?;
    // Last: the only check that reads the image (raw bytes, never as a filesystem).
    let recorded = meta.extent_hash.as_deref().ok_or(Stale::ExtentMismatch)?;
    match extent_hash(image) {
        Ok(h) if h == recorded => Ok(()),
        Ok(_) => Err(Stale::ExtentMismatch),
        Err(_) => Err(Stale::Unreadable),
    }
}

/// The rule, pure, for everything but the hash: the image's length, its toolchain, and its
/// allocated size.
pub(crate) fn check_file(
    meta: &CacheMeta,
    policy: &LayerPolicy,
    size_bytes: u64,
    len: u64,
    allocated: u64,
) -> Result<(), Stale> {
    if len != size_bytes {
        return Err(Stale::Resized);
    }
    match (&meta.toolchain_digest, &policy.toolchain_digest) {
        (Some(was), Some(now)) if was == now => {}
        _ => return Err(Stale::ToolchainChanged),
    }
    if must_rotate(allocated, len) {
        return Err(Stale::Rotate);
    }
    Ok(())
}

/// Whether an image with `allocated` bytes of `logical` must be rotated ([`ROTATE_AT`]).
pub(crate) fn must_rotate(allocated: u64, logical: u64) -> bool {
    let (num, den) = ROTATE_AT;
    allocated.saturating_mul(den) > logical.saturating_mul(num)
}

/// The bytes a file holds on the host (its allocated blocks).
pub(crate) fn allocated_bytes(md: &std::fs::Metadata) -> u64 {
    md.blocks().saturating_mul(512)
}

/// The `.meta` a promoted layer image is recorded with: its lineage (copied forward), the
/// toolchain it was built with, and the extent hash of `capture`. `None` when the toolchain is
/// unknown — such an image could never be attached, so it isn't kept.
pub(crate) fn promoted_meta(
    lineage: &CacheMeta,
    policy: &LayerPolicy,
    capture: &Path,
) -> io::Result<Option<CacheMeta>> {
    let Some(digest) = policy.toolchain_digest.clone() else {
        return Ok(None);
    };
    Ok(Some(CacheMeta {
        toolchain_digest: Some(digest),
        extent_hash: Some(extent_hash(capture)?),
        ..lineage.clone()
    }))
}

/// sha256 over a file's allocated extents: for each data extent, its offset and length and
/// then its bytes, plus the file's length. Holes are skipped (they cost nothing), so moving a
/// byte between extents, punching or filling a hole, or truncating all change the hash. Never
/// follows a symlink. The file is read as raw bytes only (P0-3).
pub(crate) fn extent_hash(path: &Path) -> io::Result<String> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let md = file.metadata()?;
    if !md.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let len = md.len();
    let fd = file.as_raw_fd();
    let mut hasher = Sha256::new();
    hasher.update(b"jkbase-extent-hash-v1\0");
    hasher.update(len.to_le_bytes());
    let mut buf = vec![0u8; 1 << 20];
    let mut at: u64 = 0;
    while at < len {
        let Some(data) = seek(fd, at, libc::SEEK_DATA)? else {
            break; // only a hole remains
        };
        let end = seek(fd, data, libc::SEEK_HOLE)?.unwrap_or(len).min(len);
        hasher.update(data.to_le_bytes());
        hasher.update((end - data).to_le_bytes());
        let mut pos = data;
        while pos < end {
            let n = usize::try_from(end - pos)
                .unwrap_or(usize::MAX)
                .min(buf.len());
            file.read_exact_at(&mut buf[..n], pos)?;
            hasher.update(&buf[..n]);
            pos += n as u64;
        }
        at = end;
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// `lseek(fd, from, whence)` for `SEEK_DATA`/`SEEK_HOLE`: `None` past the last data (`ENXIO`).
fn seek(fd: std::os::fd::RawFd, from: u64, whence: libc::c_int) -> io::Result<Option<u64>> {
    let from = libc::off_t::try_from(from).map_err(io::Error::other)?;
    // SAFETY: lseek on a file descriptor this function's caller owns for the call's duration.
    let r = unsafe { libc::lseek(fd, from, whence) };
    if r < 0 {
        let e = io::Error::last_os_error();
        return if e.raw_os_error() == Some(libc::ENXIO) {
            Ok(None)
        } else {
            Err(e)
        };
    }
    Ok(Some(r as u64))
}

/// The storage-quota check at promotion (§6.4): would keeping the capture put the project over
/// `cap_bytes`? Run with the capture already in `buildcache/{id}/` (where `build_vm` copies it),
/// so the quota footprint counts it — by allocated blocks, as every build-cache image counts —
/// while the image it replaces is gone with the jail. The deployment counted is the larger of
/// the live one and the one this build is staging (what activation will check next).
#[derive(Debug, Clone)]
pub(crate) struct QuotaGate {
    pub data_dir: PathBuf,
    pub staged: PathBuf,
    pub cap_bytes: u64,
}

impl QuotaGate {
    /// `Some(footprint)` when the project, capture included, is over its quota.
    pub(crate) fn over(&self, project_id: &str) -> Option<u64> {
        use jkbase_common::storage::{project_reserved_bytes, project_reserved_bytes_for};
        let live = project_reserved_bytes(&self.data_dir, project_id);
        let staged = project_reserved_bytes_for(&self.data_dir, project_id, &self.staged);
        let footprint = live.max(staged);
        (footprint > self.cap_bytes).then_some(footprint)
    }
}

#[cfg(test)]
#[path = "layer_tests.rs"]
mod tests;

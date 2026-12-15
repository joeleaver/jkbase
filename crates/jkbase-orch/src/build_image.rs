//! Build-VM drive images, populated from a directory **without mounting**.
//!
//! Unlike [`crate::rootfs`] (which `sudo` loopback-mounts an image to populate
//! it), these images are written with `mke2fs -d`, which lays down the
//! filesystem from a source directory entirely in userspace — no root, no loop
//! device, and crucially the host kernel never mounts/parses anything
//! (threat-model P0-3). Output is a read-only-friendly ext4 (no journal, so a RO
//! mount needs no recovery) and world-readable, so the image can be hard-linked
//! into a jail and opened by the dropped non-root build uid.

use anyhow::{Context, Result, bail};
use crate::host_io::{BuildIo, IoClass};
use std::path::Path;

/// Build a read-only ext4 image at `out_path`, populated from `src_dir` and
/// sized to the directory's contents plus `headroom_mib`. No mount, no root.
///
/// Used for runtime VMs' metadata images and by the on-box harnesses; a build's source drive
/// goes through [`build_ro_ext4_sized`]. Returns an error if `e2fsprogs` (`mkfs.ext4`) is
/// unavailable.
///
/// `class` says whose I/O the image is ([`IoClass`]): a build's drive is that build's
/// [`IoClass::Build`]; a runtime VM's metadata image (built on deploy and on a dedicated DB
/// VM's boot) is [`IoClass::Service`].
pub fn build_ro_ext4_from_dir(
    src_dir: &Path,
    out_path: &Path,
    headroom_mib: u64,
    class: IoClass<'_>,
) -> Result<()> {
    let size_bytes = ro_ext4_size(src_dir, headroom_mib, class)?;
    build_ro_ext4(src_dir, out_path, size_bytes, class)
}

/// The logical size [`build_ro_ext4_from_dir`] gives the image of `src_dir`: content + 50%
/// ext4 metadata slack + `headroom_mib`, floored at 1 MiB. Exposed so a caller can reserve
/// host disk for the image BEFORE writing it (the image never allocates more than this).
/// Build I/O, in `io`'s group: this sizes a build's source drive.
pub fn ro_ext4_size_bytes(src_dir: &Path, headroom_mib: u64, io: &BuildIo) -> Result<u64> {
    ro_ext4_size(src_dir, headroom_mib, IoClass::Build(io))
}

fn ro_ext4_size(src_dir: &Path, headroom_mib: u64, class: IoClass<'_>) -> Result<u64> {
    if !src_dir.is_dir() {
        bail!("source directory {} does not exist", src_dir.display());
    }
    let content_kib = dir_size_kib(src_dir, class)?;
    ro_ext4_size_for_kib(content_kib, headroom_mib)
        .with_context(|| format!("the image of {} is too large to size", src_dir.display()))
}

/// [`ro_ext4_size_bytes`] of a directory whose content takes `content_kib` (as `du -sk` counts
/// it), so a caller can bound the image before the directory exists. `None` on overflow.
pub fn ro_ext4_size_for_kib(content_kib: u64, headroom_mib: u64) -> Option<u64> {
    content_kib
        .checked_add(content_kib / 2)
        .and_then(|k| k.checked_add(headroom_mib.checked_mul(1024)?))
        .and_then(|k| k.max(1024).checked_mul(1024))
}

/// [`build_ro_ext4_from_dir`] at a size the caller already computed with
/// [`ro_ext4_size_bytes`] (and reserved disk for).
/// Build I/O, in `io`'s group: this packs a build's source drive.
pub fn build_ro_ext4_sized(
    src_dir: &Path,
    out_path: &Path,
    size_bytes: u64,
    io: &BuildIo,
) -> Result<()> {
    build_ro_ext4(src_dir, out_path, size_bytes, IoClass::Build(io))
}

fn build_ro_ext4(
    src_dir: &Path,
    out_path: &Path,
    size_bytes: u64,
    class: IoClass<'_>,
) -> Result<()> {
    if !src_dir.is_dir() {
        bail!("source directory {} does not exist", src_dir.display());
    }
    let status = crate::host_io::command_as(class, "truncate")?
        .arg("-s")
        .arg(size_bytes.to_string())
        .arg(out_path)
        .status()
        .with_context(|| format!("run truncate for {}", out_path.display()))?;
    if !status.success() {
        bail!("truncate failed for {} ({status})", out_path.display());
    }

    // Populate ext4 from the directory in userspace: no mount, no loop device,
    // no journal (a RO mount of a journalled fs needs recovery and fails).
    let status = crate::host_io::command_as(class, "mkfs.ext4")?
        .args(["-F", "-q", "-O", "^has_journal", "-d"])
        .arg(src_dir)
        .arg(out_path)
        .status()
        .with_context(|| {
            format!(
                "run mkfs.ext4 -d for {} (is e2fsprogs installed?)",
                out_path.display()
            )
        })?;
    if !status.success() {
        bail!("mkfs.ext4 failed for {} ({status})", out_path.display());
    }

    // World-readable: hard-linked into the jail, opened by the dropped build uid.
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(out_path)?.permissions();
    perms.set_mode(0o444);
    std::fs::set_permissions(out_path, perms)
        .with_context(|| format!("set 0444 on {}", out_path.display()))?;
    Ok(())
}

/// Create a persistent, build-uid-owned, RW ext4 cache image at `out_path` **if
/// absent** (no-op when it already exists — that is what preserves the warm cache
/// across builds). Unlike the scratch/output drives (which [`crate::jailer`]
/// `fallocate`s non-sparse to bound host-ENOSPC from thin growth), the cache is
/// long-lived and starts ~empty, so it is **sparse** (`truncate`, not `fallocate`):
/// a fresh `node`/`cargo` cache costs real blocks, not a flat multi-GiB. Host-ENOSPC
/// from cache growth is instead bounded by the build's `RLIMIT_FSIZE` + the project
/// storage quota. No mount, no root (userspace `mke2fs`); owned by the build uid so
/// the dropped guest mounts it read-write. No journal → clean RW mount. Build I/O, in `io`'s
/// group (the build about to attach it).
///
/// NB callers MUST serialize creation/use per cache image (the orchestrator's
/// per-`(project,language)` lock): `build_vm` *moves* this image into the jail and
/// back, so two concurrent users of one path would race.
pub fn build_empty_ext4(
    out_path: &Path,
    size_bytes: u64,
    uid: u32,
    gid: u32,
    io: &BuildIo,
) -> Result<()> {
    if out_path.exists() {
        return Ok(());
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create cache image dir {}", parent.display()))?;
    }
    let status = io
        .command("truncate")?
        .arg("-s")
        .arg(size_bytes.to_string())
        .arg(out_path)
        .status()
        .with_context(|| format!("run truncate for {}", out_path.display()))?;
    if !status.success() {
        bail!("truncate failed for {} ({status})", out_path.display());
    }
    let status = io
        .command("mkfs.ext4")?
        .args(["-F", "-q", "-O", "^has_journal"])
        .arg(out_path)
        .status()
        .with_context(|| {
            format!(
                "run mkfs.ext4 for {} (is e2fsprogs installed?)",
                out_path.display()
            )
        })?;
    if !status.success() {
        // Don't leave a half-formatted image that a later build would reuse.
        let _ = std::fs::remove_file(out_path);
        bail!("mkfs.ext4 failed for {} ({status})", out_path.display());
    }
    std::os::unix::fs::chown(out_path, Some(uid), Some(gid))
        .with_context(|| format!("chown cache image {} to {uid}:{gid}", out_path.display()))?;
    Ok(())
}

/// Apparent size of a directory tree in KiB, via `du -sk`.
fn dir_size_kib(dir: &Path, class: IoClass<'_>) -> Result<u64> {
    let out = crate::host_io::command_as(class, "du")?
        .arg("-sk")
        .arg(dir)
        .output()
        .context("run du")?;
    if !out.status.success() {
        bail!("du failed for {}", dir.display());
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .and_then(|n| n.parse::<u64>().ok())
        .context("parse du output")
}

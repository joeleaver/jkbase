//! Per-project on-disk storage accounting, shared by the host metering sampler
//! (jkbase-server) and the storage caps (deploy-time in jkbase-control, object-store writes
//! and data-disk sizing in jkbase-server) so all of them measure the same files.
//!
//! Counted storage = user-controllable data: the content images, the data disks, the build
//! caches, the object store, and the LIVE deployment version. The snapshot/mem files
//! (platform-managed hibernation artifacts) and retained rollback history (older
//! `deployments/v*`) are deliberately EXCLUDED — so scale-to-zero isn't penalized and a
//! project's usable quota is its live footprint, not `cap − history`. Symlinks are never
//! followed for sizing.
//!
//! Two views differ in how a data disk counts:
//! - **Billed** ([`project_storage_bytes`]): a disk's ACTUAL allocated blocks — what the host
//!   really spends, metered for usage/billing.
//! - **Reserved** ([`project_reserved_bytes`]): a disk at its full LOGICAL size — what its guest
//!   can fill between checks with no host in the loop. Every quota CHECK uses this view, so the
//!   quota bounds host capacity even if a tenant fills its disks after the check, and filling a
//!   data disk can never newly push a project over its cap (freed guest blocks aren't returned to
//!   a sparse image — the guest disk has no discard — so an allocated-blocks cap would only
//!   ratchet).
//!
//! They differ in the compressed copies of the live version's static files too: billed, never reserved.
//!
//! And the copy of a mail disk that an upgrade of the mail VM keeps for some days, with its image:
//! reserved, for the host has to hold it, but never billed.
//!
//! Known gaps, both bounded: build-cache images (`buildcache/{id}/*.img`) are also guest-fillable
//! (by the build VM's fetch phase) but count by allocated blocks in both views — reserving each
//! at its multi-GiB size would eat most default quotas (the HOST is bounded instead by the
//! server's build-disk admission, which reserves them at logical size while a build runs); and
//! an object upload still streaming is only in the object store's in-memory reservation (a
//! TTL-bounded soft cap), which a disk sized meanwhile doesn't see.

use crate::kept_mail_disks;
use crate::static_copies;
use crate::vm_paths;
use crate::vm_role::{VmRole, vm_id};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

mod disk_ask;
pub use disk_ask::{DiskAsk, DiskGrowth, disk_len};

/// Data disk size (MiB) created on first use for projects that declare volumes, unless
/// `[volumes].size` or `[database].size` asks for more.
pub const DATA_DISK_MIB: u64 = 1024;

/// How a data disk counts toward a footprint (see the module docs).
#[derive(Clone, Copy)]
enum DiskView {
    Billed,
    Reserved,
}

/// Follow the `live` symlink to the active deployment dir. read_link (not canonicalize) so a
/// dangling link mid-deploy just yields 0 deployment bytes; no live version yet → the (absent)
/// link path itself, which `dir_bytes` counts as 0.
fn live_dir(data_dir: &Path, project_id: &str) -> PathBuf {
    let live = data_dir.join("hosting").join(project_id).join("live");
    match std::fs::read_link(&live) {
        Ok(t) if t.is_absolute() => t,
        Ok(t) => live.parent().map(|p| p.join(&t)).unwrap_or(t),
        Err(_) => live,
    }
}

/// Total billed storage bytes for `project_id` under `data_dir`: the content images, the data
/// disks (app + dedicated DB, by allocated blocks), and the **live** deployment version only.
/// Retained rollback history (older `deployments/v*`) is platform-managed — bounded by a
/// deployment count, not the storage cap — and is deliberately NOT billed, so a project's usable
/// quota is its live footprint, not `cap − retained history`.
pub fn project_storage_bytes(data_dir: &Path, project_id: &str) -> u64 {
    project_storage_bytes_for(data_dir, project_id, &live_dir(data_dir, project_id))
}

/// Like [`project_storage_bytes`] but bills a specific deployment directory.
pub fn project_storage_bytes_for(data_dir: &Path, project_id: &str, deployment_dir: &Path) -> u64 {
    footprint(data_dir, project_id, deployment_dir, DiskView::Billed)
}

/// The quota-enforcement footprint of the live project: [`project_storage_bytes`] with each data
/// disk counted at its full logical size (the module docs say why).
pub fn project_reserved_bytes(data_dir: &Path, project_id: &str) -> u64 {
    project_reserved_bytes_for(data_dir, project_id, &live_dir(data_dir, project_id))
}

/// Like [`project_reserved_bytes`] but for a specific deployment directory. Used at deploy time
/// to check the NEW version against the cap before the `live` symlink is repointed to it — so the
/// cap reflects the would-be-live footprint (this one version), never the transient old+new peak,
/// and a deploy whose live footprint fits is never refused by old versions.
pub fn project_reserved_bytes_for(data_dir: &Path, project_id: &str, deployment_dir: &Path) -> u64 {
    footprint(data_dir, project_id, deployment_dir, DiskView::Reserved)
}

/// [`project_reserved_bytes`], with the mail disk apart: that one grows by its mailboxes' quotas,
/// which only the control store knows, so who grants a quota puts its new size in its place.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StorageInUse {
    /// As it is on disk now; 0 before there is one.
    pub mail_disk: u64,
    pub elsewhere: u64,
}

/// Walks the project's files, its object store too: not inside a write transaction.
pub fn storage_in_use(data_dir: &Path, project_id: &str) -> StorageInUse {
    // The disk first: made or grown before the walk, it counts too high and not too low.
    let mail_disk = std::fs::metadata(data_disk_image(data_dir, project_id, VmRole::Mail))
        .map_or(0, |md| disk_bytes(&md, DiskView::Reserved));
    StorageInUse {
        mail_disk,
        elsewhere: project_reserved_bytes(data_dir, project_id).saturating_sub(mail_disk),
    }
}

/// The deploy-time storage cap: `Some(footprint)` when deploying `deployment_dir` must be REFUSED.
/// The footprint is the would-be-live [`project_reserved_bytes_for`], with the disks as large as the
/// deploy's `[volumes].size` will make them ([`DiskGrowth`]). A deploy that grows a disk so must fit
/// within `cap`, whatever is live: its disk would be cut short. Any other is refused only when it
/// exceeds `cap` AND grows the project past what is live now: a project already over its cap (quota
/// lowered, or disks sized before the cap counted them all) may still ship a deploy that doesn't
/// grow it — refusing would lock it out of shipping fixes while bounding nothing. (Such a project
/// can trade freed object bytes for deployment bytes; its total still never grows.)
pub fn deploy_exceeds_cap(
    data_dir: &Path,
    project_id: &str,
    deployment_dir: &Path,
    cap: u64,
) -> Option<u64> {
    let growth = DiskGrowth::of_deploy(data_dir, project_id, deployment_dir);
    let footprint = project_reserved_bytes_for(data_dir, project_id, deployment_dir)
        .saturating_add(growth.map_or(0, |g| g.bytes()));
    let grows = || growth.is_some() || footprint > project_reserved_bytes(data_dir, project_id);
    (footprint > cap && grows()).then_some(footprint)
}

/// The project's data disks at their full logical size — the share of
/// [`project_reserved_bytes`] that its guests can fill without a host-side check.
pub fn data_disks_reserved_bytes(data_dir: &Path, project_id: &str) -> u64 {
    data_disk_images(data_dir, project_id)
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .fold(0, |acc, md| {
            acc.saturating_add(disk_bytes(&md, DiskView::Reserved))
        })
}

/// Host-wide: what every tenant data disk (mail VMs' included) may still claim from the data-dir
/// filesystem — each image's logical size minus its allocated blocks (the gap between the
/// Reserved and Billed views), summed over every regular file there, whatever project it is
/// (a disk outliving its project still grows). The host-side reserve that build-disk admission
/// keeps free. No `data-disks/` dir is 0; any other error is returned, never guessed at: the
/// caller fails closed.
pub fn data_disks_unallocated_bytes(data_dir: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for root in vm_paths::roots(data_dir) {
        total = total.saturating_add(unallocated_in(&root.join("data-disks"))?);
    }
    // One of them may be put back by hand, and then grows as any other.
    let mut seen = std::collections::HashSet::new();
    for kept in kept_mail_disks::all(data_dir)? {
        if seen.insert(kept.file) {
            total = total.saturating_add(kept.size.saturating_sub(kept.allocated));
        }
    }
    Ok(total)
}

fn unallocated_in(disks: &Path) -> std::io::Result<u64> {
    let entries = match std::fs::read_dir(disks) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut total = 0u64;
    for entry in entries {
        let md = match entry.and_then(|e| std::fs::symlink_metadata(e.path())) {
            Ok(md) => md,
            // Deleted between the listing and the stat: it claims nothing any more.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if md.is_file() {
            let allocated = md.blocks().saturating_mul(512);
            total = total.saturating_add(md.len().saturating_sub(allocated));
        }
    }
    Ok(total)
}

fn disk_bytes(md: &std::fs::Metadata, view: DiskView) -> u64 {
    let allocated = md.blocks().saturating_mul(512);
    match view {
        DiskView::Billed => allocated,
        // `max`: a disk is never reserved below what it already holds.
        DiskView::Reserved => allocated.max(md.len()),
    }
}

/// Whether an upgrade or a restore of a mail VM made or keeps `file`: the platform's doing, not the
/// customer's.
fn kept_by_us(file: &Path) -> bool {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    name.ends_with(".old")
        || name.ends_with(".old.part")
        || name.starts_with(kept_mail_disks::PREFIX)
}

fn footprint(data_dir: &Path, project_id: &str, deployment_dir: &Path, view: DiskView) -> u64 {
    let mut total = 0u64;

    // Content images: plain files; logical length is fine. A dedicated DB VM's own metadata
    // image (`{id}.db.ext4`) is the project's too — billed here, not on the `{id}.db` usage row.
    let billed_too = |file: &Path| matches!(view, DiskView::Reserved) || !kept_by_us(file);
    for image in vm_paths::metadata_images(data_dir, project_id).filter(|i| billed_too(i)) {
        if let Ok(md) = std::fs::metadata(image) {
            total = total.saturating_add(md.len());
        }
    }

    // Data disks: sparse images, counted per `view` (allocated blocks vs logical size). Every
    // disk the project owns counts against the ONE cap — a dedicated DB's sibling `{id}.db.img`
    // included, or a dedicated project could fill its quota on each disk.
    for disk in data_disk_images(data_dir, project_id) {
        if billed_too(&disk)
            && let Ok(md) = std::fs::metadata(&disk)
        {
            total = total.saturating_add(disk_bytes(&md, view));
        }
    }

    // Build cache drives: per-`(project,language)` sparse warm-cache images under
    // `buildcache/{id}/`. Bill ACTUAL blocks (sparse, grows on demand) like the data
    // disk. (Transiently moved into the jail during a build, so it may not be counted
    // then; quota is checked at build intake and the image returns afterwards.)
    if let Ok(entries) = std::fs::read_dir(data_dir.join("buildcache").join(project_id)) {
        for e in entries.flatten() {
            if let Ok(md) = e.metadata()
                && md.is_file()
            {
                total = total.saturating_add(md.blocks().saturating_mul(512));
            }
        }
    }

    // Build-reuse cache (`buildcache/{id}/targets/…`): a cached artifact is usually a hard
    // link to the same file in the billed deployment. Bill each distinct inode ONCE, skipping
    // the ones that deployment already paid for — link count alone would let two cache entries
    // sharing an inode (or one shared with a retained, unbilled version) bill nothing.
    let mut seen = std::collections::HashSet::new();
    collect_inodes(deployment_dir, &mut seen);
    total = total.saturating_add(unshared_file_bytes(
        &data_dir.join("buildcache").join(project_id).join("targets"),
        &mut seen,
    ));

    // Tenant object store: per-project root `objectstore/{id}` holding S3 buckets
    // (object bytes + .meta sidecars + in-flight multipart staging). Counted here so
    // it bills against the SAME storage cap and shows in the SAME metering rollup as
    // everything else — one edit covers both the deploy gate and the hourly sampler.
    total = total.saturating_add(dir_bytes(&data_dir.join("objectstore").join(project_id)));

    // The single deployment version being billed (live, or the one being
    // deployed). Excludes other retained versions; never follows symlinks.
    total = total.saturating_add(dir_bytes(deployment_dir));

    // Its files' compressed copies. Billed, but in no quota check: the host made them, so they are
    // never why a deploy or an upload is refused. They go when the project needs the room.
    if matches!(view, DiskView::Billed) {
        total = total.saturating_add(static_copies::copies_bytes_of(deployment_dir));
    }

    total
}

/// What the app VM's data disk takes up here, by allocated blocks; `None` without one. The disks of
/// the project's other VMs aren't the app's. From the host's file system alone: nothing in the image,
/// which the guest writes, is read.
pub fn app_disk_bytes(data_dir: &Path, project_id: &str) -> std::io::Result<Option<u64>> {
    for name in [format!("{project_id}.img"), format!("{project_id}.ext4")] {
        match std::fs::symlink_metadata(data_dir.join("data-disks").join(name)) {
            Ok(md) if md.is_file() => return Ok(Some(disk_bytes(&md, DiskView::Billed))),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// The project's data-disk images, one per VM that has one ([`data_disk_image`]; existing files
/// only), the copy of its mail disk that an upgrade keeps, whole or in part, and those a restore keeps:
/// each file once, for a restore that was cut off leaves second names. Shared by billing and the host's project-wide disk-size cap so both see the same disks.
pub fn data_disk_images(data_dir: &Path, project_id: &str) -> Vec<PathBuf> {
    let mail = data_disk_image(data_dir, project_id, VmRole::Mail);
    let kept = kept_mail_disks::list(data_dir, project_id).unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    VmRole::ALL
        .iter()
        .map(|role| data_disk_image(data_dir, project_id, *role))
        .chain([vm_paths::kept(&mail), vm_paths::kept_part(&mail)])
        .chain(kept.into_iter().map(|k| k.path))
        .filter(|p| p.is_file())
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| seen.insert((m.dev(), m.ino()))))
        .collect()
}

/// Where the data disk of the project's VM of `role` is, whether or not there is one.
pub fn data_disk_image(data_dir: &Path, project_id: &str, role: VmRole) -> PathBuf {
    let disks = vm_paths::data_disks(data_dir, role);
    let img = disks.join(format!("{}.img", vm_id(project_id, role)));
    match role {
        // Or the pre-substrate `{id}.ext4` it was renamed from, so billing keeps counting the
        // disk across the rename.
        VmRole::App if !img.exists() => disks.join(format!("{project_id}.ext4")),
        VmRole::App | VmRole::Db | VmRole::Mail => img,
    }
}

/// Record every `(dev, ino)` of the regular files under `dir` (never following symlinks), so
/// a file hard-linked elsewhere is billed once, where it is already counted.
fn collect_inodes(dir: &Path, seen: &mut std::collections::HashSet<(u64, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(md) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if md.is_dir() {
            collect_inodes(&entry.path(), seen);
        } else if md.is_file() {
            seen.insert((md.dev(), md.ino()));
        }
    }
}

/// Recursively sum the allocated blocks of regular files under `dir`, counting each distinct
/// inode once and skipping the ones in `seen` (already billed elsewhere). Never follows
/// symlinks. Missing dir -> 0.
pub fn unshared_file_bytes(dir: &Path, seen: &mut std::collections::HashSet<(u64, u64)>) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(md) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if md.is_dir() {
            total = total.saturating_add(unshared_file_bytes(&entry.path(), seen));
        } else if md.is_file() && seen.insert((md.dev(), md.ino())) {
            total = total.saturating_add(md.blocks().saturating_mul(512));
        }
    }
    total
}

/// Recursively sum regular-file sizes under `dir`, never following symlinks
/// (so the `live` -> deployments link is not traversed). Missing dir -> 0.
pub fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return 0,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let md = match std::fs::symlink_metadata(&path) {
            Ok(md) => md,
            Err(_) => continue,
        };
        let ft = md.file_type();
        if ft.is_symlink() {
            continue;
        } else if ft.is_dir() {
            total = total.saturating_add(dir_bytes(&path));
        } else if ft.is_file() {
            total = total.saturating_add(md.len());
        }
    }
    total
}

#[cfg(test)]
mod tests;

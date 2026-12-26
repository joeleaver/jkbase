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
//! Two views differ ONLY in how a data disk counts:
//! - **Billed** ([`project_storage_bytes`]): a disk's ACTUAL allocated blocks — what the host
//!   really spends, metered for usage/billing.
//! - **Reserved** ([`project_reserved_bytes`]): a disk at its full LOGICAL size — what its guest
//!   can fill between checks with no host in the loop. Every quota CHECK uses this view, so the
//!   quota bounds host capacity even if a tenant fills its disks after the check, and filling a
//!   data disk can never newly push a project over its cap (freed guest blocks aren't returned to
//!   a sparse image — the guest disk has no discard — so an allocated-blocks cap would only
//!   ratchet).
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

use crate::vm_paths;
use crate::vm_role::{VmRole, vm_id};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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
/// The footprint is the would-be-live [`project_reserved_bytes_for`]. Refused only when it exceeds
/// `cap` AND grows the project past what is live now: a project already over its cap (quota
/// lowered, or disks sized before the cap counted them all) may still ship a deploy that doesn't
/// grow it — refusing would lock it out of shipping fixes while bounding nothing. (Such a project
/// can trade freed object bytes for deployment bytes; its total still never grows.)
pub fn deploy_exceeds_cap(
    data_dir: &Path,
    project_id: &str,
    deployment_dir: &Path,
    cap: u64,
) -> Option<u64> {
    let footprint = project_reserved_bytes_for(data_dir, project_id, deployment_dir);
    (footprint > cap && footprint > project_reserved_bytes(data_dir, project_id))
        .then_some(footprint)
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

/// Whether an upgrade of a mail VM made or keeps `file`: the platform's doing, not the customer's.
fn for_upgrade(file: &Path) -> bool {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    name.ends_with(".old") || name.ends_with(".old.part")
}

fn footprint(data_dir: &Path, project_id: &str, deployment_dir: &Path, view: DiskView) -> u64 {
    let mut total = 0u64;

    // Content images: plain files; logical length is fine. A dedicated DB VM's own metadata
    // image (`{id}.db.ext4`) is the project's too — billed here, not on the `{id}.db` usage row.
    let billed_too = |file: &Path| matches!(view, DiskView::Reserved) || !for_upgrade(file);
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
/// only), and the copy of its mail disk that an upgrade keeps, whole or in part. Shared by billing and the host's project-wide disk-size cap so both see the same disks.
pub fn data_disk_images(data_dir: &Path, project_id: &str) -> Vec<PathBuf> {
    let mail = data_disk_image(data_dir, project_id, VmRole::Mail);
    VmRole::ALL
        .iter()
        .map(|role| data_disk_image(data_dir, project_id, *role))
        .chain([vm_paths::kept(&mail), vm_paths::kept_part(&mail)])
        .filter(|p| p.is_file())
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
mod tests {
    use super::*;
    use std::fs;

    // Hermetic temp dir without external deps; unique per (pid, tag).
    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("jkb-storage-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// The app's own disk, by blocks in use and under either name; never the database VM's.
    #[test]
    fn the_app_disk_is_the_apps_alone_and_by_blocks_in_use() {
        let t = tmp("app-disk");
        let disks = t.join("data-disks");
        assert_eq!(app_disk_bytes(&t, "p").unwrap(), None);
        std::fs::create_dir(&disks).unwrap();
        std::fs::write(disks.join("p.db.img"), vec![1u8; 1 << 20]).unwrap();
        assert_eq!(app_disk_bytes(&t, "p").unwrap(), None);
        let sparse = |name: &str, used: usize| {
            use std::io::Write;
            let mut f = std::fs::File::create(disks.join(name)).unwrap();
            f.write_all(&vec![1u8; used]).unwrap();
            f.set_len(1 << 30).unwrap();
            f.sync_all().unwrap();
        };
        sparse("p.ext4", 1 << 20);
        let used = app_disk_bytes(&t, "p").unwrap().unwrap();
        assert!((1 << 20..1 << 24).contains(&used), "{used}");
        sparse("p.img", 32 << 20);
        assert!(app_disk_bytes(&t, "p").unwrap().unwrap() >= 32 << 20);
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn unallocated_data_disk_bytes_sum_every_disks_unclaimed_remainder() {
        let dd = tmp("unallocated");
        assert_eq!(
            data_disks_unallocated_bytes(&dd).unwrap(),
            0,
            "no data-disks dir"
        );
        let disks = dd.join("data-disks");
        fs::create_dir_all(&disks).unwrap();
        // Two sparse disks (any project, an orphan included) and one fully written one.
        for (name, len) in [("a.img", 64u64 << 20), ("gone.db.img", 32 << 20)] {
            fs::File::create(disks.join(name))
                .unwrap()
                .set_len(len)
                .unwrap();
        }
        write(&disks.join("full.img"), &[1u8; 8192]);
        // Not disks: a directory and a symlink claim nothing.
        fs::create_dir_all(disks.join("sub")).unwrap();
        std::os::unix::fs::symlink(disks.join("a.img"), disks.join("link.img")).unwrap();
        let got = data_disks_unallocated_bytes(&dd).unwrap();
        let allocated: u64 = ["a.img", "gone.db.img"]
            .iter()
            .map(|n| fs::metadata(disks.join(n)).unwrap().blocks() * 512)
            .sum();
        assert_eq!(got, (96u64 << 20) - allocated);
        // A mail VM's disk is in another directory and claims as much.
        let mail = dd.join("mail/data-disks");
        fs::create_dir_all(&mail).unwrap();
        fs::File::create(mail.join("a.mail.img"))
            .unwrap()
            .set_len(8 << 20)
            .unwrap();
        assert_eq!(data_disks_unallocated_bytes(&dd).unwrap(), got + (8 << 20));
        // An unreadable listing is an error, not zero (a file where the dir should be).
        let bad = tmp("unallocated-bad");
        write(&bad.join("data-disks"), b"not a dir");
        assert!(data_disks_unallocated_bytes(&bad).is_err());
        let _ = fs::remove_dir_all(&dd);
        let _ = fs::remove_dir_all(&bad);
    }

    #[test]
    fn bills_content_plus_live_version_only_not_history() {
        let dd = tmp("live-only");
        let pid = "proj";
        write(&dd.join("content-images").join("proj.ext4"), &[0u8; 100]);
        let dep = dd.join("hosting").join(pid).join("deployments");
        write(&dep.join("v1").join("index.html"), &[0u8; 1000]); // retained history
        write(&dep.join("v2").join("index.html"), &[0u8; 50]); // live
        std::os::unix::fs::symlink(dep.join("v2"), dd.join("hosting").join(pid).join("live"))
            .unwrap();

        // Live: content(100) + v2(50) = 150; the retained v1(1000) is NOT billed.
        assert_eq!(project_storage_bytes(&dd, pid), 150);
        // Deploy-time check bills a specific version dir (content + that dir).
        assert_eq!(project_storage_bytes_for(&dd, pid, &dep.join("v1")), 1100);
        assert_eq!(project_storage_bytes_for(&dd, pid, &dep.join("v2")), 150);
        let _ = fs::remove_dir_all(&dd);
    }

    #[test]
    fn bills_build_cache_files_no_deployment_still_shares() {
        let dd = tmp("buildcache");
        let pid = "proj";
        let dep = dd.join("hosting").join(pid).join("deployments").join("v1");
        write(&dep.join("_layers").join("blob"), &[7u8; 8192]);
        std::os::unix::fs::symlink(&dep, dd.join("hosting").join(pid).join("live")).unwrap();
        let entries = dd
            .join("buildcache")
            .join(pid)
            .join("targets")
            .join("server-api");
        // Shared with the live deployment (a hard link): billed once, via the deployment.
        fs::create_dir_all(entries.join("k1")).unwrap();
        fs::hard_link(
            dep.join("_layers").join("blob"),
            entries.join("k1").join("app.erofs"),
        )
        .unwrap();
        let with_shared = project_storage_bytes(&dd, pid);
        assert_eq!(with_shared, 8192, "a shared cache file is not billed twice");
        // An entry whose deployment is gone: its own blocks are billed…
        write(&entries.join("k0").join("app.erofs"), &[1u8; 8192]);
        assert_eq!(project_storage_bytes(&dd, pid), with_shared + 8192);
        // …and a second entry sharing THAT inode adds nothing, but doesn't hide it either
        // (link count > 1 with no billed deployment behind it).
        let other = dd
            .join("buildcache")
            .join(pid)
            .join("targets")
            .join("server-web");
        fs::create_dir_all(&other).unwrap();
        fs::hard_link(
            entries.join("k0").join("app.erofs"),
            other.join("app.erofs"),
        )
        .unwrap();
        assert_eq!(project_storage_bytes(&dd, pid), with_shared + 8192);
        let _ = fs::remove_dir_all(&dd);
    }

    #[test]
    fn bills_object_store_bytes() {
        let dd = tmp("objstore");
        let pid = "proj";
        write(&dd.join("content-images").join("proj.ext4"), &[0u8; 100]);
        // Object store: a bucket dir with an object + its .meta sidecar.
        let bkt = dd.join("objectstore").join(pid).join("my-bucket");
        write(&bkt.join("deadbeef"), &[0u8; 500]);
        write(&bkt.join("deadbeef.meta"), &[0u8; 30]);
        // content(100) + object(500) + meta(30) = 630; no deployment yet.
        assert_eq!(project_storage_bytes(&dd, pid), 630);
        let _ = fs::remove_dir_all(&dd);
    }

    #[test]
    fn bills_dedicated_db_disk_allocated_blocks() {
        let dd = tmp("db-disk");
        let pid = "proj";
        let disks = dd.join("data-disks");
        fs::create_dir_all(&disks).unwrap();
        // Sparse: logical 64 MiB, nothing allocated → bills ~0, not the logical size.
        let sparse = |name: &str| {
            fs::File::create(disks.join(name))
                .unwrap()
                .set_len(64 << 20)
                .unwrap();
        };
        sparse("proj.img");
        sparse("proj.db.img");
        // Incompressible fill, so a compressing fs (btrfs/zfs) still allocates the blocks.
        let mut x = 0x9e37_79b9_u32;
        let noise: Vec<u8> = (0..1 << 20)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let base = project_storage_bytes(&dd, pid);
        assert!(
            base < (1 << 20),
            "sparse disks bill allocated blocks, got {base}"
        );
        // Real blocks written to the DB disk count against the SAME cap as the app disk.
        write(&disks.join("proj.db.img"), &noise);
        assert!(project_storage_bytes(&dd, pid) >= base + (1 << 20));
        write(&disks.join("proj.img"), &noise);
        assert!(project_storage_bytes(&dd, pid) >= base + (2 << 20));
        // The DB VM's metadata image is the project's too.
        let before = project_storage_bytes(&dd, pid);
        write(&dd.join("content-images").join("proj.db.ext4"), &[0u8; 77]);
        assert_eq!(project_storage_bytes(&dd, pid), before + 77);
        // Another project's DB disk is never billed here (exact-name match, not a prefix).
        let before = project_storage_bytes(&dd, pid);
        write(&disks.join("proj2.db.img"), &[1u8; 1 << 20]);
        write(&disks.join("proj.db.img.bak"), &[1u8; 1 << 20]);
        assert_eq!(project_storage_bytes(&dd, pid), before);
        assert_eq!(
            data_disk_images(&dd, pid),
            vec![disks.join("proj.img"), disks.join("proj.db.img")]
        );
        let _ = fs::remove_dir_all(&dd);
    }

    #[test]
    fn reserved_view_counts_disks_at_logical_size() {
        let dd = tmp("reserved");
        let pid = "proj";
        let disks = dd.join("data-disks");
        fs::create_dir_all(&disks).unwrap();
        write(&dd.join("content-images").join("proj.ext4"), &[0u8; 100]);
        let sparse = |name: &str, len: u64| {
            fs::File::create(disks.join(name))
                .unwrap()
                .set_len(len)
                .unwrap();
        };
        sparse("proj.img", 64 << 20);
        sparse("proj.db.img", 256 << 20);
        // Reserved: the content image + both disks at full size, though nothing is allocated.
        assert_eq!(
            project_reserved_bytes(&dd, pid),
            100 + (64 << 20) + (256 << 20)
        );
        assert_eq!(
            data_disks_reserved_bytes(&dd, pid),
            (64 << 20) + (256 << 20)
        );
        // Billed: allocated blocks only — a small fraction of the reservation.
        assert!(project_storage_bytes(&dd, pid) < 100 + (1 << 20));
        // Filling a disk inside its size does not move the reservation (no ratchet to lock on).
        let f = fs::OpenOptions::new()
            .write(true)
            .open(disks.join("proj.db.img"))
            .unwrap();
        std::os::unix::fs::FileExt::write_all_at(&f, &[7u8; 4096], 1 << 20).unwrap();
        f.sync_all().unwrap();
        assert_eq!(
            project_reserved_bytes(&dd, pid),
            100 + (64 << 20) + (256 << 20)
        );
        // A deployment dir counts in both views.
        let dep = dd.join("hosting").join(pid).join("deployments").join("v1");
        write(&dep.join("index.html"), &[0u8; 50]);
        assert_eq!(
            project_reserved_bytes_for(&dd, pid, &dep),
            150 + (64 << 20) + (256 << 20)
        );
        let _ = fs::remove_dir_all(&dd);
    }

    #[test]
    fn deploy_cap_counts_reserved_disks_but_never_locks_out_a_non_growing_deploy() {
        let dd = tmp("deploy-cap");
        let pid = "proj";
        let disks = dd.join("data-disks");
        fs::create_dir_all(&disks).unwrap();
        // A 1000-byte DB disk (logical; nothing written) + a live 100-byte version.
        fs::File::create(disks.join("proj.db.img"))
            .unwrap()
            .set_len(1000)
            .unwrap();
        let deps = dd.join("hosting").join(pid).join("deployments");
        write(&deps.join("v1").join("f"), &[0u8; 100]);
        std::os::unix::fs::symlink(deps.join("v1"), dd.join("hosting").join(pid).join("live"))
            .unwrap();
        write(&deps.join("v2").join("f"), &[0u8; 200]);
        // The disk counts at full size: 1000 + 200 > 1100 though barely any block is allocated.
        assert_eq!(
            deploy_exceeds_cap(&dd, pid, &deps.join("v2"), 1100),
            Some(1200)
        );
        assert_eq!(deploy_exceeds_cap(&dd, pid, &deps.join("v2"), 1200), None);
        // Already over the cap (1100 live > 500): a same-size or smaller deploy still ships…
        write(&deps.join("v3").join("f"), &[0u8; 100]);
        assert_eq!(deploy_exceeds_cap(&dd, pid, &deps.join("v3"), 500), None);
        // …a growing one does not.
        assert_eq!(
            deploy_exceeds_cap(&dd, pid, &deps.join("v2"), 500),
            Some(1200)
        );
        let _ = fs::remove_dir_all(&dd);
    }

    /// The customer didn't ask for it; the host's disk has to hold it.
    #[test]
    fn what_an_upgrade_keeps_counts_in_the_quota_and_isnt_billed() {
        let dd = tmp("mail-kept");
        let disk = data_disk_image(&dd, "p", VmRole::Mail);
        let image = vm_paths::metadata_image(&dd, &vm_id("p", VmRole::Mail));
        write(&disk, &[1; 8192]);
        write(&image, &[1; 100]);
        let billed = project_storage_bytes(&dd, "p");
        let reserved = project_reserved_bytes(&dd, "p");
        assert!(billed >= 8192 + 100, "the disk and image that serve are");
        for (kept, size) in [
            (vm_paths::kept(&disk), 8192),
            (vm_paths::kept_part(&disk), 4096),
            (vm_paths::kept(&image), 100),
        ] {
            let before = project_reserved_bytes(&dd, "p");
            write(&kept, &vec![1; size]);
            assert_eq!(project_storage_bytes(&dd, "p"), billed, "{kept:?}");
            assert!(project_reserved_bytes(&dd, "p") >= before + size as u64);
        }
        assert!(reserved < project_reserved_bytes(&dd, "p"));
        // A project may be called what it likes.
        write(&data_disk_image(&dd, "p.old", VmRole::App), &[1; 8192]);
        assert!(project_storage_bytes(&dd, "p.old") >= 8192);
        let _ = fs::remove_dir_all(&dd);
    }

    /// Its guest can't fill it, but the host's disk has to hold it.
    #[test]
    fn the_copy_of_a_mail_disk_counts_as_the_projects() {
        let dd = tmp("mail-copy");
        let disk = data_disk_image(&dd, "p", VmRole::Mail);
        fs::create_dir_all(disk.parent().unwrap()).unwrap();
        let mut mib = 0;
        for (path, size) in [
            (disk.clone(), 4),
            (vm_paths::kept(&disk), 8),
            (vm_paths::kept_part(&disk), 16),
        ] {
            fs::File::create(path).unwrap().set_len(size << 20).unwrap();
            mib += size;
            assert_eq!(data_disks_reserved_bytes(&dd, "p"), mib << 20);
        }
        assert_eq!(data_disks_reserved_bytes(&dd, "p2"), 0);
        let _ = fs::remove_dir_all(&dd);
    }

    #[test]
    fn data_disk_images_falls_back_to_legacy_ext4() {
        let dd = tmp("legacy-disk");
        let disks = dd.join("data-disks");
        assert!(data_disk_images(&dd, "p").is_empty());
        write(&disks.join("p.ext4"), &[0u8; 8]);
        assert_eq!(data_disk_images(&dd, "p"), vec![disks.join("p.ext4")]);
        // A directory squatting the DB-disk name is not a disk.
        fs::create_dir_all(disks.join("p.db.img")).unwrap();
        assert_eq!(data_disk_images(&dd, "p"), vec![disks.join("p.ext4")]);
        let _ = fs::remove_dir_all(&dd);
    }

    #[test]
    fn no_live_symlink_bills_content_only() {
        let dd = tmp("no-live");
        let pid = "p";
        write(&dd.join("content-images").join("p.ext4"), &[0u8; 42]);
        // History on disk but no `live` symlink yet -> not billed.
        write(
            &dd.join("hosting")
                .join(pid)
                .join("deployments")
                .join("v1")
                .join("f"),
            &[0u8; 999],
        );
        assert_eq!(project_storage_bytes(&dd, pid), 42);
        let _ = fs::remove_dir_all(&dd);
    }
}

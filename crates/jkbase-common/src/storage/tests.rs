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
    std::os::unix::fs::symlink(dep.join("v2"), dd.join("hosting").join(pid).join("live")).unwrap();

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
    std::os::unix::fs::symlink(deps.join("v1"), dd.join("hosting").join(pid).join("live")).unwrap();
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

/// As an upgrade's copy does: in the quota and on the host, and nobody pays for it. While a restore is cut
/// off, a second name of the disk in use is no second disk.
#[test]
fn the_disks_a_restore_keeps_count_as_an_upgrades_copy() {
    let dd = tmp("mail-replaced");
    let disk = data_disk_image(&dd, "p", VmRole::Mail);
    write(&disk, &[1; 8192]);
    let (billed, reserved) = (
        project_storage_bytes(&dd, "p"),
        project_reserved_bytes(&dd, "p"),
    );
    let own = dd.join(kept_mail_disks::ROOT).join("p");
    fs::create_dir_all(&own).unwrap();
    fs::hard_link(&disk, own.join("mail-replaced-m-1.img")).unwrap();
    assert_eq!(project_reserved_bytes(&dd, "p"), reserved);
    let host = data_disks_unallocated_bytes(&dd).unwrap();
    let kept = own.join("mail-replaced-m-1-upgrade.img");
    fs::File::create(&kept).unwrap().set_len(1 << 20).unwrap();
    // An app's replaced disk is counted as before: not at all.
    write(&own.join("replaced-1.img"), &[1; 4096]);
    assert_eq!(project_reserved_bytes(&dd, "p"), reserved + (1 << 20));
    assert_eq!(project_storage_bytes(&dd, "p"), billed);
    assert_eq!(storage_in_use(&dd, "p").elsewhere, 1 << 20);
    assert_eq!(data_disks_unallocated_bytes(&dd).unwrap(), host + (1 << 20));
    fs::remove_file(&kept).unwrap();
    assert_eq!(project_reserved_bytes(&dd, "p"), reserved);
    let _ = fs::remove_dir_all(&dd);
}

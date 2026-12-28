//! The way back from wherever the driver of an upgrade was killed: always the old disk and layers,
//! or nothing boots.

use super::super::keeper::tests::{Rig, enable, rig};
use super::*;
use crate::mail_vm::unproven_tests::Disk as CountedDisk;
use jkbase_control::store::{UPGRADE_COPY_KEPT_SECS, Upgrade};
use jkbase_substrate::disk_copy::Copies;
use std::sync::atomic::Ordering;

const OLD: &[u8] = b"old";
const NEW: &[u8] = b"new";

/// `shop` serves with an old disk and image; its upgrade was just begun, `now` = 1.
async fn begun() -> (Rig, Kept) {
    let r = rig();
    r.on().await;
    let k = Kept::of(r.dir.path(), "shop");
    std::fs::create_dir_all(k.image.parent().unwrap()).unwrap();
    std::fs::write(&k.disk, OLD).unwrap();
    std::fs::write(&k.image, OLD).unwrap();
    r.store.begin_mail_upgrade(&r.plane(), false, 1).unwrap();
    (r, k)
}

fn step(r: &Rig, to: UpgradeMove) {
    let went = r.store.step_mail_upgrade(&r.plane(), to).unwrap();
    assert!(went.is_some());
}

/// How far the driver came.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Killed {
    Copying,
    CopyInPart,
    CopyWhole,
    Trying,
    ImageKept,
    NewVersionRan,
    Back,
    DiskBack,
    ImageBack,
}
use Killed as K;

const ALL: [Killed; 9] = [
    K::Copying,
    K::CopyInPart,
    K::CopyWhole,
    K::Trying,
    K::ImageKept,
    K::NewVersionRan,
    K::Back,
    K::DiskBack,
    K::ImageBack,
];

/// The files and the record as a driver killed at `at` leaves them.
async fn killed(at: Killed) -> (Rig, Kept) {
    let (r, k) = begun().await;
    step(&r, UpgradeMove::Copy);
    if at >= K::CopyInPart {
        std::fs::write(&k.part, b"ol").unwrap();
    }
    if at >= K::CopyWhole {
        std::fs::write(&k.part, OLD).unwrap();
        std::fs::rename(&k.part, &k.copy).unwrap();
    }
    if at >= K::Trying {
        let copy_ino = inode(&k.copy).unwrap().unwrap();
        step(&r, UpgradeMove::Try { copy_ino });
    }
    if at >= K::ImageKept {
        std::fs::hard_link(&k.image, &k.old_image).unwrap();
    }
    if at >= K::NewVersionRan {
        std::fs::remove_file(&k.image).unwrap();
        std::fs::write(&k.image, NEW).unwrap();
        std::fs::write(&k.disk, NEW).unwrap();
    }
    if at >= K::Back {
        step(&r, UpgradeMove::Back("it didn't answer"));
    }
    if at >= K::DiskBack {
        std::fs::rename(&k.copy, &k.disk).unwrap();
    }
    if at >= K::ImageBack {
        std::fs::rename(&k.old_image, &k.image).unwrap();
    }
    (r, k)
}

#[track_caller]
fn old_version_only(k: &Kept, at: impl std::fmt::Debug) {
    assert_eq!(std::fs::read(&k.disk).unwrap(), OLD, "{at:?}");
    assert_eq!(std::fs::read(&k.image).unwrap(), OLD, "{at:?}");
    for left in [&k.copy, &k.part, &k.old_image] {
        assert!(!left.exists(), "{at:?}: {left:?}");
    }
}

fn record(r: &Rig) -> Upgrade {
    r.plane().upgrade.unwrap()
}

#[tokio::test]
async fn wherever_it_was_killed_the_old_version_is_put_back() {
    for at in ALL {
        let (r, k) = killed(at).await;
        r.round(true).await;
        old_version_only(&k, at);
        assert_eq!(r.plane().state, PlaneState::Starting, "{at:?}");
        assert_eq!(record(&r).step, UpgradeStep::WentBack, "{at:?}");
        assert_eq!(r.vm().await, None, "{at:?}: stopped, to boot from cold");
        let why = record(&r).why.unwrap();
        assert_eq!(why.contains("interrupted"), at < K::Back, "{at:?}: {why}");
    }
}

/// A revocation in the middle, and then an approval: the new version's disk is never booted.
#[tokio::test]
async fn revoked_and_enabled_again_it_is_put_back_before_it_starts() {
    for at in ALL {
        let (r, k) = killed(at).await;
        r.store.revoke_mail("shop", "", 2).unwrap();
        r.round(true).await;
        assert_eq!(r.plane().reserved_mem_mib, 0, "{at:?}: first its memory");
        r.store.approve_mail("shop", "", 3).unwrap();
        enable(&r.store);
        assert_eq!(r.plane().state, PlaneState::Starting);
        assert!(r.store.mail_vm_may_run("shop").is_err(), "{at:?}");
        r.round(true).await;
        old_version_only(&k, at);
        assert_eq!(r.plane().state, PlaneState::Starting, "{at:?}");
        assert!(r.store.mail_vm_may_run("shop").is_ok(), "{at:?}");
    }
}

/// While it isn't over, no other project's can begin.
#[tokio::test]
async fn one_that_stays_revoked_is_put_back_too() {
    let (r, k) = killed(K::NewVersionRan).await;
    r.store.revoke_mail("shop", "", 2).unwrap();
    r.round(true).await;
    r.round(true).await;
    old_version_only(&k, "revoked");
    assert_eq!(r.plane().state, PlaneState::Revoked);
    assert!(!r.plane().in_upgrade());
}

/// Failed in the middle, or revoked right at its beginning.
#[tokio::test]
async fn a_failed_one_and_one_never_driven_are_put_back() {
    let (r, k) = killed(K::NewVersionRan).await;
    let failed = PlaneStep::Failed("x");
    r.store.step_mailbox_plane(&r.plane(), failed).unwrap();
    r.round(true).await;
    old_version_only(&k, "failed");
    assert_eq!(r.plane().state, PlaneState::Failed, "a retry comes next");

    let (r, k) = begun().await;
    r.store.revoke_mail("shop", "", 2).unwrap();
    r.round(true).await;
    r.round(true).await;
    old_version_only(&k, "never driven");
    assert!(!r.plane().in_upgrade());
}

#[tokio::test]
async fn deleted_in_the_middle_nothing_is_left() {
    for at in ALL {
        let (r, k) = killed(at).await;
        std::fs::write(&k.proven, b"").unwrap();
        r.store.delete_mailbox_plane("shop", 2).unwrap();
        r.round(true).await;
        for file in [&k.disk, &k.image, &k.copy, &k.part, &k.old_image, &k.proven] {
            assert!(!file.exists(), "{at:?}: {file:?}");
        }
        assert!(r.store.mail_vms_to_remove().unwrap().is_empty(), "{at:?}");
        assert!(places::unknown(r.dir.path(), |_| false).is_empty());
    }
}

/// The new version passed its checks, and may have served: the control store was put back from a
/// backup made in the middle, or the driver was killed before it opened the plane.
#[tokio::test]
async fn a_proven_disk_is_never_replaced() {
    for at in [K::NewVersionRan, K::Back] {
        for copy_expired in [false, true] {
            let (r, k) = killed(at).await;
            std::fs::write(&k.proven, b"").unwrap();
            if copy_expired {
                k.remove().unwrap();
            }
            r.round(true).await;
            assert_eq!(std::fs::read(&k.disk).unwrap(), NEW, "{at:?}");
            assert_eq!(std::fs::read(&k.image).unwrap(), NEW, "{at:?}");
            assert!(!k.copy.exists() && !k.old_image.exists() && k.proven.exists());
            assert_eq!(r.plane().state, PlaneState::Starting, "{at:?}");
            assert!(
                record(&r).new_stays,
                "{at:?}: nobody is told that the old one is back"
            );
            let why = record(&r).why.unwrap();
            assert_eq!(why.contains("stays"), at < K::Back, "{why}");
            assert!(r.store.mail_vm_may_run("shop").is_ok());
        }
    }
}

/// A newer version's state: its files are that version's to move.
#[tokio::test]
async fn a_state_this_build_doesnt_know_is_left_alone() {
    let (r, _k) = killed(K::Back).await;
    let mut plane = r.plane();
    assert!(to_undo(&plane));
    plane.state = PlaneState::Unknown;
    assert!(!to_undo(&plane));
}

/// An image kept by an earlier upgrade, which this one hadn't deleted yet, names older layers still.
#[tokio::test]
async fn an_older_image_isnt_put_back() {
    let (r, k) = killed(K::CopyWhole).await;
    std::fs::write(&k.old_image, b"older").unwrap();
    r.round(true).await;
    old_version_only(&k, "older");
}

/// Neither file is the disk of before: nothing boots and nothing is deleted, until one is.
#[tokio::test]
async fn without_the_old_disk_nothing_boots_and_nothing_goes() {
    let (r, k) = killed(K::NewVersionRan).await;
    let aside = k.copy.with_extension("aside");
    std::fs::rename(&k.copy, &aside).unwrap();
    std::fs::write(&k.copy, b"another").unwrap();
    r.round(true).await;
    let plane = r.plane();
    assert_eq!(plane.state, PlaneState::Failed);
    assert!(plane.failure.unwrap().contains("copy"));
    assert_eq!(record(&r).step, UpgradeStep::Back);
    assert!(r.store.mail_vm_may_run("shop").is_err());
    assert_eq!(std::fs::read(&k.disk).unwrap(), NEW);
    assert_eq!(std::fs::read(&k.copy).unwrap(), b"another");
    assert_eq!(std::fs::read(&k.old_image).unwrap(), OLD);
    // The operator finds it.
    std::fs::rename(&aside, &k.copy).unwrap();
    r.no_pause();
    r.round(true).await;
    old_version_only(&k, "found");
    assert!(!r.plane().in_upgrade());
}

/// The copy that no step has on record may be all there is of the mail.
#[tokio::test]
async fn a_copy_stays_when_the_disk_is_missing() {
    let (r, k) = killed(K::CopyWhole).await;
    std::fs::remove_file(&k.disk).unwrap();
    r.round(true).await;
    assert_eq!(r.plane().state, PlaneState::Failed);
    assert_eq!(std::fs::read(&k.copy).unwrap(), OLD);
}

#[tokio::test]
async fn another_planes_files_arent_touched() {
    let (r, k) = killed(K::NewVersionRan).await;
    std::fs::write(k.disk.with_extension("mbx"), "mbx-other").unwrap();
    r.round(true).await;
    assert_eq!(r.plane().state, PlaneState::Failed);
    assert_eq!(std::fs::read(&k.disk).unwrap(), NEW);
    assert_eq!(std::fs::read(&k.copy).unwrap(), OLD);
}

/// A VM that may still run writes to the disk that would be replaced.
#[tokio::test]
async fn no_file_moves_before_the_vm_is_proven_over() {
    let (r, k) = killed(K::NewVersionRan).await;
    let disk = Arc::new(CountedDisk::default());
    disk.pinned.lock().unwrap().insert("shop.mail".into());
    disk.stuck.store(true, Ordering::SeqCst);
    r.keeper.platform.lock().await.data_disk = disk.clone();
    r.round(true).await;
    assert_eq!(std::fs::read(&k.disk).unwrap(), NEW);
    assert_eq!(std::fs::read(&k.image).unwrap(), NEW);
    assert_eq!(std::fs::read(&k.copy).unwrap(), OLD);
    assert_eq!(record(&r).step, UpgradeStep::Back, "nothing boots");
    disk.stuck.store(false, Ordering::SeqCst);
    r.no_pause();
    r.round(true).await;
    old_version_only(&k, "over");
}

/// The plane isn't what the caller saw: he does nothing on what he knew.
#[tokio::test]
async fn a_late_undo_does_nothing() {
    for at in [K::NewVersionRan, K::Back] {
        let (r, k) = killed(at).await;
        let seen = r.plane();
        r.store.revoke_mail("shop", "", 2).unwrap();
        let now = r.plane();
        undo(&r.keeper.platform, &seen).await.unwrap();
        assert_eq!(r.plane(), now, "{at:?}");
        assert_eq!(std::fs::read(&k.disk).unwrap(), NEW, "{at:?}");
        assert!(
            r.vm().await.is_some(),
            "{at:?}: whoever revoked it stops it"
        );
    }
}

/// `shop` serves with the new version since `now` = 1, and has kept the old one's disk.
async fn kept() -> (Rig, Kept) {
    let (r, k) = killed(K::NewVersionRan).await;
    std::fs::write(&k.proven, b"").unwrap();
    step(&r, UpgradeMove::Proven { now: 1 });
    (r, k)
}

#[tokio::test]
async fn the_kept_disk_goes_after_its_time_and_the_new_one_stays() {
    let (r, k) = kept().await;
    let last = 1 + UPGRADE_COPY_KEPT_SECS;
    let expire = async |now| expire(&r.store, r.dir.path(), &r.plane(), now).await;
    expire(last - 1).await.unwrap();
    assert_eq!(std::fs::read(&k.copy).unwrap(), OLD);
    assert!(r.plane().upgrade.is_some());
    // Without the disk that serves it is the last there is of the mail.
    let aside = k.disk.with_extension("aside");
    std::fs::rename(&k.disk, &aside).unwrap();
    assert!(expire(last).await.is_err());
    assert!(k.copy.exists() && r.plane().upgrade.is_some());
    std::fs::rename(&aside, &k.disk).unwrap();
    expire(last).await.unwrap();
    assert!(!k.copy.exists() && !k.old_image.exists());
    assert!(k.proven.exists(), "it says so of the disk that stays");
    assert_eq!(std::fs::read(&k.disk).unwrap(), NEW);
    assert_eq!(std::fs::read(&k.image).unwrap(), NEW);
    assert_eq!(r.plane().upgrade, None);
    expire(last).await.unwrap();
}

/// Nobody has seen the restored disk serve. No error either: an off or revoked plane is asked at each round.
#[tokio::test]
async fn in_a_hold_the_kept_disk_stays_whatever_its_time() {
    let (r, k) = kept().await;
    let p = r.plane();
    r.store
        .hold_restored_mail("shop", &p.mbx_id, 7, 5, 2)
        .unwrap();
    let p = r.plane();
    assert_eq!(record(&r).step, UpgradeStep::Kept);
    expire(&r.store, r.dir.path(), &p, u64::MAX).await.unwrap();
    assert!(k.copy.exists() && r.plane().upgrade.is_some());
}

/// By the keeper, whatever the plane's state is; it was kept in 1970.
#[tokio::test]
async fn the_keeper_deletes_a_kept_disk_of_a_revoked_plane_too() {
    let (r, k) = kept().await;
    r.store.revoke_mail("shop", "", 2).unwrap();
    r.round(true).await;
    assert!(!k.copy.exists() && k.disk.exists());
    assert_eq!(r.plane().upgrade, None);
    assert_eq!(r.plane().reserved_mem_mib, 0, "and goes on with its step");
}

/// A copy of `shop`'s sleeping disk that still reads, with the disk's lease.
pub(in crate::mail_vm) async fn copied_asleep(r: &Rig) -> Copies {
    let plat = r.keeper.platform.lock().await;
    let copies = plat.data_disk.copies_of(DISK).unwrap().clone();
    let ttl = std::time::Duration::from_secs(60);
    let token = plat.lease.acquire(DISK, &plat.host_id, ttl).await.unwrap();
    let _at_work = copies.prepare(DISK).unwrap();
    let d = copies.build(DISK).unwrap().upgrade().unwrap();
    d.freeze_asleep().unwrap();
    assert!(copies.keep(DISK, token).is_none(), "the copy has no lease");
    copies
}

/// Nothing is left of that copy, and its lease can be had by anybody.
pub(in crate::mail_vm) async fn copy_is_over(r: &Rig, copies: &Copies) {
    assert!(copies.is_clear(DISK).unwrap(), "the copy goes on");
    let plat = r.keeper.platform.lock().await;
    let ttl = std::time::Duration::from_secs(60);
    let token = plat.lease.acquire(DISK, "another-host", ttl).await;
    plat.lease.release(&token.unwrap()).await.unwrap();
}

const DISK: &str = "shop.mail";

/// Or the next boot would go on to the copy's device, over the file of before.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs root, loops and device-mapper; TMPDIR on a real disk"]
async fn a_disk_put_back_ends_its_copy_first() {
    let (r, k) = killed(K::NewVersionRan).await;
    let disk = std::fs::File::options().write(true).open(&k.disk).unwrap();
    disk.set_len(8 << 20).unwrap();
    drop(disk);
    let copies = copied_asleep(&r).await;
    r.round(true).await;
    old_version_only(&k, "copied");
    copy_is_over(&r, &copies).await;
}

/// A revocation ends an upgrade wherever it is: the lease, in nobody's hands but this step's, is released
/// all the same, or the mail VM could never boot again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs root, loops and device-mapper; TMPDIR on a real disk"]
async fn an_upgrade_ended_while_it_ends_a_copy_loses_no_lease() {
    let (r, k) = begun().await;
    let disk = std::fs::File::options().write(true).open(&k.disk).unwrap();
    disk.set_len(8 << 20).unwrap();
    drop(disk);
    let copies = copied_asleep(&r).await;
    let lock = stop::lock(&r.keeper.platform, "shop").await.unwrap();
    let ends = end_copy_for_good(&r.keeper.platform, lock);
    // Asked once, and dropped.
    let asked = tokio::time::timeout(std::time::Duration::ZERO, ends).await;
    assert!(asked.is_err(), "it was over at once: this shows nothing");
    // It has the lock until it is done.
    drop(stop::lock(&r.keeper.platform, "shop").await.unwrap());
    copy_is_over(&r, &copies).await;
}

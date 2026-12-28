//! Mail VMs' disks in the disk lanes: each result that docs/disk-backups-design.md, "Mail disks",
//! defines, from the plane's row to a copy at the provider that opens again.

use super::disk_copy::{NotFrozen, Outcome, Skip};
use super::disk_round::{DiskLane, DiskReport, DiskState, Size};
use super::disk_stand_in::{MB, Rig, limits, rig};
use crate::mail_vm::restore_mark::{self, Mark};
use crate::offsite::restore_disk::mark::FileIs;
use crate::vm_identity::VmRole;
use anyhow::anyhow;
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::disk_backup::DiskCopyFailure;
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_common::vm_paths;
use jkbase_control::store::{MailboxPlane, PlaneState, PlaneStep, Store, UpgradeMove};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const ROOM: u64 = 64 * MAIL_VM_SHARE_MIB as u64;

/// `tenant`'s project `id` with a mail server that came up, and its disk. No app disk.
pub(super) fn mail(r: &Rig, id: &str, tenant: &str) -> ItemId {
    let (p, _) = r.project(id, tenant);
    Rig::turn_off(&r.store, &p);
    std::fs::rename(r.devices.image(id), r.devices.image(&vm(id))).unwrap();
    r.store.approve_mail(id, "", 1).unwrap();
    plane_on(&r.store, &r.devices.dir, id, tenant);
    item(r, id)
}

/// And the disk is the plane's, by the file beside it.
fn plane_on(store: &Store, dir: &Path, id: &str, tenant: &str) {
    store.enable_mailboxes(id, tenant, ROOM, 1).unwrap();
    let seen = store.mailbox_plane(id).unwrap().unwrap();
    let seen = store.record_mail_vm(&seen).unwrap().plane;
    beside(dir, id, &seen.mbx_id);
    store
        .step_mailbox_plane(&seen, PlaneStep::On)
        .unwrap()
        .unwrap();
}

/// What the file beside the mail disk of `id` says.
fn beside(dir: &Path, id: &str, says: &str) {
    let disks = vm_paths::data_disks(dir, VmRole::Mail);
    std::fs::create_dir_all(&disks).unwrap();
    std::fs::write(disks.join(format!("{}.mbx", vm(id))), says).unwrap();
}

pub(super) fn vm(id: &str) -> String {
    format!("{id}.mail")
}

fn item(r: &Rig, id: &str) -> ItemId {
    let all = r.store.mail_disks().unwrap();
    all.iter().find(|d| d.project.id == id).unwrap().item
}

pub(super) struct Lane {
    pub(super) state: DiskState,
    lane: DiskLane,
}

pub(super) fn lane() -> Lane {
    Lane {
        state: DiskState::with(limits()),
        lane: DiskLane::new(Size::Small),
    }
}

pub(super) async fn round(r: &Rig, l: &mut Lane) -> DiskReport {
    let devices = r.devices();
    let round = r.worker.disks_round(&devices, &l.state, &mut l.lane);
    let report = round.await.unwrap();
    r.assert_nothing_left();
    report
}

pub(super) fn copied(report: &DiskReport) -> Vec<&str> {
    let done = report.done.iter();
    done.filter(|(_, o)| *o == Outcome::Copied)
        .map(|(vm, _)| vm.as_str())
        .collect()
}

/// End to end, with apps' disk backups not even on offer: copied, and what the provider holds opens as the
/// disk it was, under a record the keeper reads as mail.
#[tokio::test]
async fn a_mail_disk_is_copied_with_nothing_turned_on() {
    let mut r = rig().await;
    r.worker.setup.offer_disk_backups = false;
    let item = mail(&r, "shop", "t");
    let (_, apps) = r.project("app", "t");
    let mut l = lane();
    assert_eq!(copied(&round(&r, &mut l).await), ["shop.mail"]);
    assert!(r.copies(&apps).is_empty(), "apps' aren't on offer");
    let records = r.records();
    assert_eq!((records.len(), records[0].kind), (1, ItemKind::Mail));
    assert_eq!(records[0].item, item);
    let disk = std::fs::read(r.devices.image("shop.mail")).unwrap();
    assert!(r.restored(&records[0]).await == disk);
    let copy = &r.copies(&item)[0];
    assert_eq!((copy.verdict, copy.billed_bytes), (None, None));
    assert!(round(&r, &mut l).await.done.is_empty(), "not due for a day");
}

/// A server with no mailboxes and no backups turned on doesn't even look at its devices.
#[tokio::test]
async fn with_nothing_to_copy_no_device_is_asked() {
    let mut r = rig().await;
    r.worker.setup.offer_disk_backups = false;
    r.devices.said().occupied = true;
    let report = round(&r, &mut lane()).await;
    assert!(report.in_the_way.is_none() && report.done.is_empty());
}

/// Asleep, off or revoked the disk stays, and so do its copies: a new record, nothing uploaded.
#[tokio::test]
async fn an_unchanged_disk_of_a_revoked_plane_is_recorded_again() {
    let r = rig().await;
    let item = mail(&r, "shop", "t");
    r.devices.said().asleep.insert(vm("shop"));
    let mut l = lane();
    round(&r, &mut l).await;
    r.store.revoke_mail("shop", "why", 2).unwrap();
    let state = r.store.mailbox_plane("shop").unwrap().unwrap().state;
    assert_eq!(state, PlaneState::Revoked);
    let c = &r.copies(&item)[0];
    // Bad would be copied whole; a day old it is due.
    let first = r.held("o/");
    age(&r, &item);
    let p = r.store.get_project("shop").unwrap().unwrap();
    let devices = r.devices();
    let turn = Default::default();
    let done = r
        .worker
        .copy_disk(&devices, &l.state.shared, &p, item, &turn);
    assert_eq!(done.await.unwrap(), Outcome::Repeated);
    assert_eq!(r.held("o/"), first);
    let all = r.copies(&item);
    assert_eq!(all.len(), 2);
    assert_eq!(all[1].main, c.main);
}

/// The next copy's record needs another second than the last's.
fn age(r: &Rig, item: &ItemId) {
    let last = r.copies(item)[0].taken_unix;
    while super::worker::now_unix() <= last {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Begun before the look or while the VM's lock was waited for: no copy, no failure, and one after it.
#[tokio::test]
async fn in_an_upgrade_there_is_no_copy_and_after_it_there_is() {
    for meanwhile in [false, true] {
        let r = rig().await;
        let item = mail(&r, "shop", "t");
        let store = r.store.clone();
        let begin = move |_: &str| {
            let plane = store.mailbox_plane("shop").unwrap().unwrap();
            store.begin_mail_upgrade(&plane, false, 5).unwrap();
        };
        match meanwhile {
            true => *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(begin)),
            false => begin(""),
        }
        let mut l = lane();
        let report = round(&r, &mut l).await;
        let skipped = Outcome::Skipped(Skip::InBetween);
        assert_eq!(report.done, [(vm("shop"), skipped)], "{meanwhile}");
        assert!(report.failed.is_empty());
        r.assert_no_copy(&item);
        let frozen = r.log().iter().any(|l| l.starts_with("freeze"));
        assert_eq!(frozen, meanwhile, "a known upgrade's VM isn't even paused");
        *r.devices.on_freeze.lock().unwrap() = None;
        let plane = r.store.mailbox_plane("shop").unwrap().unwrap();
        let ended = UpgradeMove::Refused("why");
        let ended = r.store.step_mail_upgrade(&plane, ended).unwrap();
        ended.unwrap();
        l.state.try_all_now();
        assert_eq!(copied(&round(&r, &mut l).await), ["shop.mail"]);
    }
}

fn shop(store: &Store) -> MailboxPlane {
    store.mailbox_plane("shop").unwrap().unwrap()
}

const RESTORE: u64 = 7;

fn mark(dir: &Path, plane: &MailboxPlane) {
    let image = std::fs::metadata(dir.join("shop.mail.img")).unwrap();
    let mark = Mark {
        restored_at: RESTORE,
        taken_unix: 1,
        record: "r/1".into(),
        file: FileIs::of(&image).unwrap(),
        before: None,
        fit_before: false,
    };
    restore_mark::put(dir, plane, &mark).unwrap();
}

/// Known by the store's row alone or by the mark beside the disk alone, begun before the look or while the
/// VM's lock was waited for: no copy until it is through, and then one though the mark is still there.
#[tokio::test]
async fn until_a_restore_is_through_there_is_no_copy() {
    for (by_mark, meanwhile) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("mark {by_mark}, meanwhile {meanwhile}");
        let r = rig().await;
        let item = mail(&r, "shop", "t");
        let (store, dir) = (r.store.clone(), r.devices.dir.clone());
        let hold = |store: &Store| {
            let id = shop(store).mbx_id;
            store
                .hold_restored_mail("shop", &id, RESTORE, 1, 5)
                .unwrap();
        };
        let begin = move |_: &str| match by_mark {
            true => mark(&dir, &shop(&store)),
            false => hold(&store),
        };
        match meanwhile {
            true => *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(begin)),
            false => begin(""),
        }
        let mut l = lane();
        let report = round(&r, &mut l).await;
        let skipped = Outcome::Skipped(Skip::InBetween);
        assert_eq!(report.done, [(vm("shop"), skipped)], "{case}");
        assert!(report.failed.is_empty(), "{case}");
        r.assert_no_copy(&item);
        let frozen = r.log().iter().any(|l| l.starts_with("freeze"));
        assert_eq!(frozen, meanwhile, "{case}");
        *r.devices.on_freeze.lock().unwrap() = None;
        hold(&r.store);
        r.store
            .mail_restore_through(&shop(&r.store), 6)
            .unwrap()
            .unwrap();
        l.state.try_all_now();
        assert_eq!(copied(&round(&r, &mut l).await), ["shop.mail"], "{case}");
    }
}

/// What the file beside the disk says can't be told, or it is another plane's or nobody's: a failure, which
/// is kept and shown, never a copy under this plane's name.
#[tokio::test]
async fn a_disk_that_cant_be_told_is_not_copied() {
    for (says, meanwhile) in [
        (Some("{id}\n{"), false),
        (Some("{id}\n{"), true),
        (Some("mbx-another"), false),
        (Some("mbx-another"), true),
        (None, false),
    ] {
        let r = rig().await;
        let item = mail(&r, "shop", "t");
        let (dir, id) = (r.devices.dir.clone(), shop(&r.store).mbx_id);
        let (at, now) = (dir.clone(), says.map(|s| s.replace("{id}", &id)));
        let begin = move |_: &str| match &now {
            Some(now) => beside(&at, "shop", now),
            None => {
                let disks = vm_paths::data_disks(&at, VmRole::Mail);
                std::fs::remove_file(disks.join("shop.mail.mbx")).unwrap();
            }
        };
        match meanwhile {
            true => *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(begin)),
            false => begin(""),
        }
        let mut l = lane();
        let report = round(&r, &mut l).await;
        assert_eq!(report.failed, [(vm("shop"), 1)], "{says:?} {meanwhile}");
        r.assert_no_copy(&item);
        let row = r.store.get_backup_item(&item).unwrap().unwrap();
        assert!(row.last_attempt.unwrap().failed.is_some());
        *r.devices.on_freeze.lock().unwrap() = None;
        beside(&dir, "shop", &id);
        l.state.try_all_now();
        assert_eq!(copied(&round(&r, &mut l).await), ["shop.mail"]);
    }
}

/// The plane goes while its disk is read: nothing is recorded, and one made anew starts with no copies.
#[tokio::test]
async fn a_deleted_planes_disk_is_never_the_next_ones() {
    let r = rig().await;
    let old = mail(&r, "shop", "t");
    let store = r.store.clone();
    let dir = r.devices.dir.clone();
    let delete = move |_: &str| {
        let mbx_id = store.mailbox_plane("shop").unwrap().unwrap().mbx_id;
        store.delete_mailbox_plane("shop", 9).unwrap();
        store.mail_vm_removed(&mbx_id).unwrap();
        plane_on(&store, &dir, "shop", "t");
    };
    *r.devices.on_freeze.lock().unwrap() = Some(Arc::new(delete));
    let devices = r.devices();
    let (p, l, turn) = (
        r.store.get_project("shop").unwrap().unwrap(),
        lane(),
        Default::default(),
    );
    let done = r
        .worker
        .copy_disk(&devices, &l.state.shared, &p, old, &turn);
    assert_eq!(done.await.unwrap(), Outcome::Skipped(Skip::Off));
    *r.devices.on_freeze.lock().unwrap() = None;
    r.assert_no_copy(&old);
    let new = item(&r, "shop");
    assert_ne!(new, old);
    assert!(r.copies(&new).is_empty());
}

/// A move that can't be made, a hung VM's too, and no room for the snapshot are failures: kept with the
/// item and tried again.
#[tokio::test]
async fn a_failure_is_kept_and_tried_again() {
    let r = rig().await;
    let item = mail(&r, "shop", "t");
    let mut l = lane();
    let last = |r: &Rig| {
        let row = r.store.get_backup_item(&item).unwrap().unwrap();
        row.last_attempt.unwrap().failed
    };
    let failed = NotFrozen::Failed(anyhow!("the VM can't be paused"));
    r.devices.said().refuse.push_back(failed);
    assert_eq!(round(&r, &mut l).await.failed, [(vm("shop"), 1)]);
    assert_eq!(last(&r), Some(DiskCopyFailure::Other));
    let room = l.state.shared.limits.room.clone();
    l.state.shared.limits.room = Arc::new(move |p| {
        let mut room = room(p)?;
        room.free = 1;
        Ok(room)
    });
    l.state.try_all_now();
    assert_eq!(round(&r, &mut l).await.failed, [(vm("shop"), 2)]);
    assert_eq!(last(&r), Some(DiskCopyFailure::NoRoom));
    l.state.shared.limits.room = limits().room;
    l.state.try_all_now();
    assert_eq!(copied(&round(&r, &mut l).await), ["shop.mail"]);
    assert_eq!(last(&r), None);
}

/// A server that ends in the middle: whatever await that is, nothing is left, and the next one copies.
#[test]
fn a_copy_cut_off_leaves_nothing_and_is_made_by_the_next_server() {
    let mut rt = tokio::runtime::Builder::new_current_thread();
    let rt = rt.enable_all().max_blocking_threads(1).build().unwrap();
    rt.block_on(async {
        let r = rig().await;
        let item = mail(&r, "shop", "t");
        let slow = |_: &str| std::thread::sleep(Duration::from_millis(100));
        *r.devices.on_chunk.lock().unwrap() = Some(Arc::new(slow));
        {
            let (devices, mut l) = (r.devices(), lane());
            let round = r.worker.disks_round(&devices, &l.state, &mut l.lane);
            let cut = tokio::time::timeout(Duration::from_millis(50), round).await;
            assert!(cut.is_err(), "it was over before it was cut off");
        }
        *r.devices.on_chunk.lock().unwrap() = None;
        // The one thread there is does this after all that the round had asked of it.
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(20);
        while r.devices.said().in_place > 0 {
            assert!(std::time::Instant::now() < end, "a snapshot is left");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        r.assert_nothing_left();
        r.devices.said().may_hang = false;
        assert!(r.copies(&item).is_empty());
        assert_eq!(copied(&round(&r, &mut lane()).await), ["shop.mail"]);
    });
}

/// Both lanes at once: copied once, never two snapshots (the stand-in panics).
#[tokio::test]
async fn two_rounds_at_once_copy_it_once() {
    let r = rig().await;
    let item = mail(&r, "shop", "t");
    let (devices, state) = (r.devices(), DiskState::with(limits()));
    let (mut a, mut b) = (DiskLane::new(Size::Small), DiskLane::new(Size::Large));
    let (a, b) = tokio::join!(
        r.worker.disks_round(&devices, &state, &mut a),
        r.worker.disks_round(&devices, &state, &mut b),
    );
    assert_eq!(a.unwrap().done.len() + b.unwrap().done.len(), 1);
    assert_eq!(r.copies(&item).len(), 1);
}

/// Neither a broken mail disk nor its tenant's many apps, one of them slow, keep others waiting: by the
/// second turn of each, another tenant's app and every mail disk have had theirs.
#[tokio::test]
async fn mail_and_apps_do_not_starve_each_other() {
    let r = rig().await;
    for n in 0..5 {
        r.project(&format!("a{n}"), "t1");
    }
    mail(&r, "a5", "t1");
    mail(&r, "z", "t2");
    r.project("b", "t2");
    r.devices.said().broken.insert(vm("z"));
    let mut l = lane();
    let report = round(&r, &mut l).await;
    assert_eq!(report.failed, [(vm("z"), 1)]);
    let order = copied(&report);
    assert_eq!(order.len(), 7);
    let at = |id: &str| order.iter().position(|c| *c == id).unwrap();
    assert!(at("a5.mail") <= 3 && at("b") <= 3, "{order:?}");
    assert!(at("a1") > at("a5.mail"), "{order:?}");
}

/// Written to since: copied whole, by the disk alone and not the VM's word.
#[tokio::test]
async fn a_changed_disk_is_copied_whole() {
    let r = rig().await;
    let item = mail(&r, "shop", "t");
    r.devices.said().asleep.insert(vm("shop"));
    let l = lane();
    let (devices, p, turn) = (
        r.devices(),
        r.store.get_project("shop").unwrap().unwrap(),
        Default::default(),
    );
    let copy = || {
        r.worker
            .copy_disk(&devices, &l.state.shared, &p, item, &turn)
    };
    assert_eq!(copy().await.unwrap(), Outcome::Copied);
    let img = File::options()
        .write(true)
        .open(r.devices.image("shop.mail"));
    img.unwrap().write_all_at(b"mail", MB as u64).unwrap();
    age(&r, &item);
    assert_eq!(copy().await.unwrap(), Outcome::Copied);
    let copies = r.copies(&item);
    assert_ne!(copies[0].main, copies[1].main);
}

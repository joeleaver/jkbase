use super::*;
use crate::mail_vm::unproven_tests::vm_of;
use jkbase_common::layers::RuntimeLayers;
use jkbase_common::mailbox::MailboxFacts;
use jkbase_control::store::PlaneEnable;
use jkbase_control::store::test_support::mail_sender;
use serde_json::json;

pub(in crate::mail_vm) struct Rig {
    pub(in crate::mail_vm) dir: tempfile::TempDir,
    pub(in crate::mail_vm) store: Store,
    pub(in crate::mail_vm) keeper: Arc<Keeper>,
}

/// A project `shop` whose mailboxes were just enabled. No mail layer, so no boot can succeed.
pub(in crate::mail_vm) fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("s.redb")).unwrap();
    let project = json!({"id": "shop", "name": "shop", "tenant_id": "t1", "created_at": 1});
    store
        .create_project(&serde_json::from_value(project).unwrap())
        .unwrap();
    store.approve_mail("shop", "", 1).unwrap();
    enable(&store);
    rig_of(dir, store)
}

/// The host as it starts with this store, in which `shop` has mailboxes. No VM runs.
pub(in crate::mail_vm) fn rig_of(dir: tempfile::TempDir, store: Store) -> Rig {
    let mut plat = PlatformState::for_test(dir.path(), store.clone());
    plat.data_disk = Arc::new(crate::data_disk::DisksByRole::open(dir.path()).unwrap());
    let about = Platform {
        domain: "example.com".into(),
        source: SourceOffer {
            published: None,
            unpublished: Some("shop=https://example.com/source".into()),
            on_request: None,
        },
    };
    let keeper = Keeper::for_test(Arc::new(Mutex::new(plat)), dir.path(), about);
    Rig { dir, store, keeper }
}

pub(in crate::mail_vm) fn enable(store: &Store) -> MailboxPlane {
    let share = u64::from(jkbase_common::mailbox::MAIL_VM_SHARE_MIB);
    match store.enable_mailboxes("shop", "t1", share, 1).unwrap() {
        PlaneEnable::Enabled(p) => p,
        other => panic!("{other:?}"),
    }
}

impl Rig {
    pub(in crate::mail_vm) fn plane(&self) -> MailboxPlane {
        self.store.mailbox_plane("shop").unwrap().unwrap()
    }
    pub(in crate::mail_vm) async fn round(&self, available: bool) {
        let mut steps = self.keeper.round(available).await;
        while steps.join_next().await.is_some() {}
    }
    pub(in crate::mail_vm) fn disk(&self) -> std::path::PathBuf {
        vm_paths::data_disks(self.dir.path(), VmRole::Mail).join("shop.mail.img")
    }
    /// As after a first boot that went well.
    pub(in crate::mail_vm) async fn on(&self) {
        let plane = self.store.record_mail_vm(&self.plane()).unwrap().plane;
        places::claim(self.dir.path(), &plane, true).unwrap();
        let size = self.store.mail_disk_mib("shop").unwrap() << 20;
        let disk = std::fs::File::create(self.disk()).unwrap();
        disk.set_len(size).unwrap();
        self.store
            .step_mailbox_plane(&plane, PlaneStep::On)
            .unwrap();
        let mut plat = self.keeper.platform.lock().await;
        plat.vm_states
            .insert("shop.mail".into(), VmLifecycle::Running);
    }
    pub(in crate::mail_vm) async fn vm(&self) -> Option<VmLifecycle> {
        let plat = self.keeper.platform.lock().await;
        plat.vm_states.get("shop.mail").copied()
    }
    pub(in crate::mail_vm) fn block(&self, bandwidth_blocked: bool) {
        let status = json!({"project_id": "shop", "bandwidth_blocked": bandwidth_blocked,
            "blocked_reason": null, "blocked_at": 1, "blocked_month": 1});
        let status = serde_json::from_value(status).unwrap();
        self.store.save_quota_status(&status).unwrap();
    }
    /// What waits for its next try may have it now.
    pub(in crate::mail_vm) fn no_pause(&self) {
        self.keeper.pace(|p| *p = Pace::default());
    }
}

/// A server that can do mailboxes, on a host where nobody has any: as before it could.
#[tokio::test]
async fn nothing_happens_while_nobody_has_mailboxes() {
    assert!(available());
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("t.redb")).unwrap();
    mail_sender(&store, "shop", "t1", "shop.example", false, 1);
    let r = rig_of(dir, store);
    r.round(true).await;
    // The loops themselves, for a while.
    let loops = run(r.keeper.clone());
    let _ = tokio::time::timeout(Duration::from_millis(300), loops).await;
    assert_eq!(r.vm().await, None);
    let disks = vm_paths::data_disks(r.dir.path(), VmRole::Mail);
    assert_eq!(std::fs::read_dir(disks).unwrap().count(), 0);
    assert!(r.store.list_mailbox_planes().unwrap().is_empty());
    assert!(r.store.needs().unwrap().is_empty());
}

/// Offered once they have memory, and for good where there are any: with the memory taken away
/// again, an edge told "no mailboxes" would send their mail back.
#[test]
fn offered_with_memory_or_where_somebody_has_them() {
    let dir = tempfile::tempdir().unwrap();
    let open = |name: &str| Store::open(&dir.path().join(name)).unwrap();
    let on = |store: &Store, budget| crate::mail_vm::switched_on(store, budget).unwrap();
    let store = open("plane");
    mail_sender(&store, "shop", "t1", "shop.example", false, 1);
    assert!(!on(&store, 0) && on(&store, 1));
    enable(&store);
    assert!(on(&store, 0));
    let store = open("need");
    let need = jkbase_common::needs::MAILBOXES;
    store.add_need(&dir.path().join("needs"), &need, 1).unwrap();
    assert!(on(&store, 0));
}

#[tokio::test]
async fn a_boot_without_a_mail_layer_fails_with_the_reason_and_waits() {
    let r = rig();
    r.round(true).await;
    let plane = r.plane();
    assert_eq!(plane.state, PlaneState::Failed);
    assert!(
        plane.failure.as_deref().unwrap().contains("layer"),
        "{plane:?}"
    );
    assert!(plane.vm_recorded && plane.reserved_mem_mib > 0);
    // Not hammered: the next round leaves it.
    r.round(true).await;
    assert_eq!(r.plane(), plane);
    r.keeper.pace(|p| *p = Pace::default());
    r.round(true).await;
    assert!(r.plane().state_seq > plane.state_seq, "a retry");
}

#[tokio::test]
async fn a_revoked_plane_gives_its_memory_back_once_its_vm_is_gone_and_keeps_its_disk() {
    let r = rig();
    r.store.record_mail_vm(&r.plane()).unwrap();
    places::claim(r.dir.path(), &r.plane(), true).unwrap();
    let disk = vm_paths::data_disks(r.dir.path(), VmRole::Mail).join("shop.mail.img");
    std::fs::write(&disk, b"mail").unwrap();
    r.store.revoke_mail("shop", "", 2).unwrap();
    assert!(r.plane().reserved_mem_mib > 0);
    r.round(true).await;
    assert_eq!(r.plane().reserved_mem_mib, 0);
    assert!(disk.exists());
}

/// Off and on again boots the same disk; its mail deleted, only the mail VM's files go.
#[tokio::test]
async fn off_keeps_the_disk_and_deleting_the_mail_takes_it_but_not_the_apps() {
    let r = rig();
    r.on().await;
    std::fs::write(r.disk(), b"mail").unwrap();
    let app = jkbase_common::storage::data_disk_image(r.dir.path(), "shop", VmRole::App);
    std::fs::create_dir_all(app.parent().unwrap()).unwrap();
    std::fs::write(&app, b"app").unwrap();
    let off = || r.store.disable_mailboxes("shop", "t1", 2).unwrap();
    off();
    r.round(true).await;
    assert_eq!((r.vm().await, r.plane().reserved_mem_mib), (None, 0));
    assert_eq!(std::fs::read(r.disk()).unwrap(), b"mail");
    r.round(true).await;
    assert_eq!(r.plane().state, PlaneState::Off, "and stays");
    let old = enable(&r.store).mbx_id;
    places::check(r.dir.path(), &r.plane()).unwrap();
    off();
    // Killed between the store's word and the removal: another keeper finds it on record.
    r.store.delete_mailboxes("shop", "t1", 3).unwrap();
    assert!(r.disk().exists());
    let again = rig_of(r.dir, r.store);
    again.round(true).await;
    assert!(!again.disk().exists() && !again.disk().with_extension("mbx").exists());
    assert!(again.store.mail_vms_to_remove().unwrap().is_empty());
    assert_eq!(again.store.mail_vm_memory().unwrap().reserved_mib, 0);
    assert_eq!(std::fs::read(&app).unwrap(), b"app");
    assert_ne!(enable(&again.store).mbx_id, old);
}

/// Deleted and enabled again: the new plane never gets what the old one left.
#[tokio::test]
async fn a_replaced_plane_is_removed_before_the_new_one_starts() {
    let r = rig();
    let old = r.plane();
    r.store.record_mail_vm(&old).unwrap();
    places::claim(r.dir.path(), &old, true).unwrap();
    let image = vm_paths::metadata_image(r.dir.path(), "shop.mail");
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    std::fs::write(&image, b"old").unwrap();
    // Its disk of before a restore, and another plane's.
    let own = r.dir.path().join("disk-restore/shop");
    std::fs::create_dir_all(&own).unwrap();
    let kept = |id: &str| own.join(format!("mail-replaced-{id}-5.img"));
    for id in [old.mbx_id.as_str(), "mbx-another"] {
        std::fs::write(kept(id), b"mail").unwrap();
    }
    r.store.delete_mailbox_plane("shop", 2).unwrap();
    // Until what the old one left is gone nothing of the new one may be made; a budget for both.
    let share = u64::from(jkbase_common::mailbox::MAIL_VM_SHARE_MIB);
    let on = r
        .store
        .enable_mailboxes("shop", "t1", 2 * share, 3)
        .unwrap();
    assert!(matches!(on, PlaneEnable::Enabled(_)), "{on:?}");
    r.round(true).await;
    assert!(!kept(&old.mbx_id).exists() && kept("mbx-another").exists());
    assert!(r.store.mail_vms_to_remove().unwrap().is_empty());
    assert!(!image.exists());
    assert_eq!(r.plane().state, PlaneState::Starting, "one step at a time");
    r.round(true).await;
    assert_eq!(r.plane().state, PlaneState::Failed, "its own first boot");
    places::check(r.dir.path(), &r.plane()).unwrap();
}

#[tokio::test]
async fn files_the_store_calls_deleted_but_name_another_plane_stay() {
    let r = rig();
    let old = r.plane();
    r.store.record_mail_vm(&old).unwrap();
    let mut other = old.clone();
    other.mbx_id = "mbx-other".into();
    places::claim(r.dir.path(), &other, true).unwrap();
    let disk = vm_paths::data_disks(r.dir.path(), VmRole::Mail).join("shop.mail.img");
    std::fs::write(&disk, b"mail").unwrap();
    r.store.delete_mailbox_plane("shop", 2).unwrap();
    r.round(true).await;
    assert!(disk.exists());
    assert_eq!(r.store.mail_vms_to_remove().unwrap().len(), 1);
}

#[test]
fn what_comes_next() {
    let plane = |state: &str, recorded: bool, mem: u32| -> MailboxPlane {
        serde_json::from_value(json!({
            "mbx_id": "m", "project_id": "shop", "tenant_id": "t", "generation": "g",
            "state": state, "vm_recorded": recorded, "reserved_mem_mib": mem,
            "max_mailboxes": 1, "created_unix": 0,
        }))
        .unwrap()
    };
    let same = Differs::default();
    let of = |state, d| next(false, Some(&plane(state, true, 640)), d);
    assert_eq!(of("starting", same), Next::Boot);
    assert_eq!(of("failed", same), Next::Retry);
    assert_eq!(of("on", same), Next::Nothing);
    assert_eq!(of("upgrading", same), Next::Nothing);
    for ended in ["off", "revoked"] {
        assert_eq!(of(ended, same), Next::Stop);
        assert_eq!(
            next(false, Some(&plane(ended, true, 0)), same),
            Next::Nothing
        );
        assert_eq!(
            next(false, Some(&plane(ended, false, 640)), same),
            Next::Nothing
        );
    }
    let grows = Differs {
        disk_grows: true,
        ..same
    };
    let facts = Differs {
        facts: true,
        ..same
    };
    let lost = Differs {
        disk_lost: true,
        ..facts
    };
    assert_eq!(of("on", lost), Next::Lost);
    assert_eq!(of("on", grows), Next::Grow);
    assert_eq!(of("on", facts), Next::Tell);
    let (mut dead, mut hangs) = (grows, facts);
    (dead.dead, hangs.disk_hangs) = (true, true);
    for d in [dead, hangs] {
        let then = ["on", "starting", "upgrading", "revoked"].map(|s| of(s, d));
        assert_eq!(then, [Next::Revive, Next::Boot, Next::Nothing, Next::Stop]);
    }
    assert_eq!(
        next(true, Some(&plane("starting", false, 640)), same),
        Next::Remove
    );
    assert_eq!(next(false, None, same), Next::Nothing);
}

impl Rig {
    fn facts(&self) -> MailboxFacts {
        let about = &self.keeper.about;
        about
            .facts(&self.store, &self.plane(), &a_plan(), None)
            .unwrap()
    }

    /// An image that says what the server would now, changed by `change`.
    fn bake(&self, change: impl FnOnce(&mut MailboxFacts)) {
        let mut facts = self.facts();
        change(&mut facts);
        let image = vm_paths::metadata_image(self.dir.path(), "shop.mail");
        std::fs::create_dir_all(image.parent().unwrap()).unwrap();
        let stage = tempfile::tempdir().unwrap();
        let json = serde_json::to_vec(&facts).unwrap();
        std::fs::write(stage.path().join(facts.file()), json).unwrap();
        let (paths, layers) = (a_plan().layer_paths, a_plan().runtime_layers);
        let json = serde_json::to_vec(&paths).unwrap();
        std::fs::write(stage.path().join("_layerpaths.json"), json).unwrap();
        let json = serde_json::to_vec(&layers).unwrap();
        std::fs::write(stage.path().join(RuntimeLayers::FILE), json).unwrap();
        let _ = std::fs::remove_file(&image);
        let class = jkbase_orch::host_io::IoClass::Service;
        jkbase_orch::build_image::build_ro_ext4_from_dir(stage.path(), &image, 1, class).unwrap();
    }

    fn differ(&self) -> bool {
        let plane = self.plane();
        self.keeper
            .facts_differ(&self.store, self.dir.path(), &plane)
    }

    /// The disk is a tenth of what the quotas ask for, and the host has promised all its room.
    fn no_room_to_grow(&self) {
        let sized = |path: &Path, len| std::fs::File::create(path).unwrap().set_len(len).unwrap();
        sized(&self.disk(), 100 << 20);
        sized(&self.disk().with_file_name("big.mail.img"), 8 << 40);
    }
}

/// Other facts are found until the image has them, not only the first time it is looked at.
#[tokio::test]
async fn other_facts_are_noticed_until_the_image_has_them() {
    let r = rig();
    r.bake(|f| f.hostname = "old.example.com".into());
    assert!(r.differ() && r.differ());
    r.bake(|_| ());
    assert!(!r.differ());
}

/// Or the hold of a restore would stay for as long as this server runs.
#[tokio::test(start_paused = true)]
async fn facts_that_couldnt_be_read_are_asked_for_again() {
    let r = rig();
    assert!(!r.differ(), "no image");
    r.bake(|f| f.hostname = "old.example.com".into());
    assert!(!r.differ(), "not at every round");
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(r.differ());
}

const RESTORED: u64 = 1_798_000_000_000_000;

/// The end of a restore's hold is told to the VM as other facts, with a start; `restored_at` stays, or
/// it would start once more.
#[tokio::test]
async fn the_facts_hold_the_queue_for_as_long_as_the_hold_lasts() {
    let r = rig();
    let facts = || r.facts();
    let before = facts();
    assert_eq!((before.restored_at, before.hold_queue), (None, false));

    let mbx = r.plane().mbx_id;
    (r.store.hold_restored_mail("shop", &mbx, RESTORED, 1, 2)).unwrap();
    let held = facts();
    assert_eq!((held.restored_at, held.hold_queue), (Some(RESTORED), true));
    assert_eq!(held.validate(), Ok(()));

    r.store.mail_restore_through(&r.plane(), 3).unwrap();
    let after = facts();
    assert_eq!(
        (after.restored_at, after.hold_queue),
        (Some(RESTORED), false)
    );
}

/// Without that start the plane is open and delivers nothing. Neither a disk that can't grow keeps it
/// from coming, nor that the facts were compared, and right, before the restore and in it.
#[tokio::test]
async fn the_hold_ends_with_a_start_though_the_disk_has_no_room_to_grow() {
    let r = rig();
    r.on().await;
    r.bake(|_| ());
    r.no_room_to_grow();
    // For the disk alone it isn't taken down.
    r.round(true).await;
    assert!(!r.differ());
    assert_eq!(r.plane().state, PlaneState::On);

    let mbx = r.plane().mbx_id;
    (r.store.hold_restored_mail("shop", &mbx, RESTORED, 1, 2)).unwrap();
    r.bake(|_| ());
    assert!(!r.differ());
    r.store.mail_restore_through(&r.plane(), 3).unwrap();
    let through = r.plane();
    assert_eq!(through.state, PlaneState::On);
    r.round(true).await;
    // There is no layer here to start from: that it was tried is what counts.
    let plane = r.plane();
    assert_eq!(plane.state, PlaneState::Failed, "{plane:?}");
    assert!(plane.state_seq > through.state_seq);
}

#[tokio::test]
async fn a_disk_the_host_has_no_room_to_grow_boots_as_it_is() {
    let r = rig();
    let disk = vm_paths::data_disks(r.dir.path(), VmRole::Mail).join("shop.mail.img");
    let size = |mib: u64| {
        let f = std::fs::File::create(&disk).unwrap();
        f.set_len(mib << 20).unwrap();
        crate::mail_vm::disk_mib(&r.store, r.dir.path(), "shop").unwrap()
    };
    assert_eq!(size(512), 512);
    // Another disk that is promised more than any host has.
    let huge = vm_paths::data_disks(r.dir.path(), VmRole::Mail).join("big.mail.img");
    std::fs::File::create(huge)
        .unwrap()
        .set_len(8 << 40)
        .unwrap();
    assert_eq!(size(100), 100);
}

/// The store may have been put back from a backup: it doesn't know the disk that is there.
#[tokio::test]
async fn deleting_a_project_leaves_a_mail_disk_of_another_plane() {
    let r = rig();
    let old = r.plane();
    let mut other = old.clone();
    other.mbx_id = "mbx-other".into();
    places::claim(r.dir.path(), &other, true).unwrap();
    let disk = vm_paths::data_disks(r.dir.path(), VmRole::Mail).join("shop.mail.img");
    std::fs::write(&disk, b"mail").unwrap();
    r.store.record_mail_vm(&old).unwrap();
    r.store.delete_mailbox_plane("shop", 2).unwrap();
    let app = vm_of(&r.keeper.platform, "shop").await;
    let planes = r.keeper.planes();
    let torn_down = || crate::teardown::handle_teardown(&app, &planes);
    torn_down().await.unwrap();
    assert!(disk.exists());

    // Its own goes at once, and the record when the keeper has cut the sessions.
    std::fs::write(disk.with_extension("mbx"), &old.mbx_id).unwrap();
    torn_down().await.unwrap();
    assert!(!disk.exists());
    assert_eq!(r.store.mail_vms_to_remove().unwrap().len(), 1);
    r.round(true).await;
    assert!(r.store.mail_vms_to_remove().unwrap().is_empty());
}

/// However long the pause its boots have earned, and with every boot slot taken.
#[tokio::test]
async fn an_end_waits_for_no_boot() {
    let r = rig();
    r.round(true).await;
    assert_eq!(r.plane().state, PlaneState::Failed);
    let mbx_id = r.plane().mbx_id;
    r.keeper
        .pace(|p| (0..20).for_each(|_| p.tried(&mbx_id, Try::Boot)));
    let _slow = r.keeper.boots.acquire_many(AT_ONCE as u32).await.unwrap();
    r.store.revoke_mail("shop", "", 2).unwrap();
    assert!(r.plane().reserved_mem_mib > 0);
    r.round(true).await;
    assert_eq!(r.plane().reserved_mem_mib, 0);
    r.store.delete_mailbox_plane("shop", 3).unwrap();
    assert_eq!(r.store.mail_vms_to_remove().unwrap().len(), 1);
    r.round(true).await;
    assert!(r.store.mail_vms_to_remove().unwrap().is_empty());
}

/// Whoever has the VM may be using what a boot prepares and a removal deletes.
#[tokio::test(start_paused = true)]
async fn a_busy_vm_is_neither_booted_nor_removed() {
    let r = rig();
    let locks = r.keeper.platform.lock().await.vm_locks.clone();
    let busy = || locks.try_lock("shop.mail").unwrap();
    let held = busy();
    r.round(true).await;
    let plane = r.plane();
    let why = plane.failure.as_deref().unwrap();
    assert!(why.contains("still waking"), "{plane:?}");
    let disks = vm_paths::data_disks(r.dir.path(), VmRole::Mail);
    assert_eq!(std::fs::read_dir(&disks).unwrap().count(), 0);
    drop(held);
    r.keeper.pace(|p| *p = Pace::default());
    r.round(true).await;
    let plane = r.plane();
    assert!(plane.failure.unwrap().contains("layer"));

    std::fs::write(r.disk(), b"mail").unwrap();
    r.store.delete_mailbox_plane("shop", 2).unwrap();
    let held = busy();
    r.round(true).await;
    assert!(r.disk().exists());
    assert_eq!(r.store.mail_vms_to_remove().unwrap().len(), 1);
    drop(held);
    r.keeper.pace(|p| *p = Pace::default());
    r.round(true).await;
    assert!(!r.disk().exists());
    assert!(r.store.mail_vms_to_remove().unwrap().is_empty());
}

#[tokio::test]
async fn a_new_plane_doesnt_wait_for_an_old_ones_failures() {
    let r = rig();
    r.round(true).await;
    let old = r.plane();
    r.store.delete_mailbox_plane("shop", 2).unwrap();
    r.round(true).await;
    enable(&r.store);
    assert_ne!(r.plane().mbx_id, old.mbx_id);
    r.round(true).await;
    assert_eq!(r.plane().state, PlaneState::Failed, "it was tried");
}

/// One with a boot slot to wait for isn't held at it: it may be revoked meanwhile.
#[tokio::test]
async fn a_boot_without_a_slot_is_left_to_a_later_round() {
    let r = rig();
    let slow = r.keeper.boots.acquire_many(AT_ONCE as u32).await.unwrap();
    let before = r.plane();
    r.round(true).await;
    assert_eq!(r.plane(), before);
    drop(slow);
    r.round(true).await;
    assert_eq!(r.plane().state, PlaneState::Failed);
}

#[tokio::test]
async fn one_that_stops_answering_is_started_again() {
    let r = rig();
    r.on().await; // without a slot, so there is nobody to answer
    let mut rounds = 0;
    while r.plane().state == PlaneState::On {
        assert_eq!(r.vm().await, Some(VmLifecycle::Running));
        rounds += 1;
        assert!(rounds < 100, "never noticed");
        r.round(true).await;
    }
    assert!(rounds > 5, "given up after {rounds}");
    assert_eq!(r.plane().state, PlaneState::Starting);
    assert_eq!(r.vm().await, None);
    r.round(true).await;
    assert_eq!(r.plane().state, PlaneState::Failed, "it was booted at once");
}

#[tokio::test]
async fn one_that_sleeps_owes_no_answer() {
    let r = rig();
    r.on().await;
    for state in [VmLifecycle::Hibernated, VmLifecycle::Waking] {
        let mut plat = r.keeper.platform.lock().await;
        plat.vm_states.insert("shop.mail".into(), state);
        drop(plat);
        for _ in 0..50 {
            r.round(true).await;
        }
        assert_eq!(r.plane().state, PlaneState::On);
        assert_eq!(r.vm().await, Some(state));
    }
}

/// Found while nobody asks for it, not at its next start; one that runs is left with what it has.
#[tokio::test]
async fn one_asleep_without_its_disk_has_failed() {
    for state in [None, Some(VmLifecycle::Hibernated)] {
        let r = rig();
        r.on().await;
        std::fs::remove_file(r.disk()).unwrap();
        r.round(true).await;
        assert_eq!(r.plane().state, PlaneState::On);
        assert_eq!(r.vm().await, Some(VmLifecycle::Running));
        {
            let mut plat = r.keeper.platform.lock().await;
            plat.vm_states.remove("shop.mail");
            plat.vm_states
                .extend(state.map(|s| ("shop.mail".into(), s)));
        }
        r.round(true).await;
        let plane = r.plane();
        assert_eq!(plane.state, PlaneState::Failed);
        assert!(plane.failure.as_deref().unwrap().contains("is missing"));
        r.round(true).await;
        assert_eq!(r.plane(), plane, "and rests");
    }
}

/// Its memory stays taken until the proof, asked for again after a pause that is the end's own.
#[tokio::test(start_paused = true)]
async fn a_revoked_vm_that_hangs_is_ended_once_it_can_be() {
    let r = rig();
    r.on().await;
    let leaf = r.dir.path().join("cgroup/jkbase-mail/shop");
    std::fs::create_dir_all(leaf.join("held")).unwrap();
    // Found silent and to be revived, which its hanging prevents.
    while r.plane().state == PlaneState::On {
        r.round(true).await;
    }
    r.store.revoke_mail("shop", "", 2).unwrap();
    assert!(r.keeper.pace(|p| p.may_end("shop")), "its first end");
    r.round(true).await;
    assert!(r.plane().reserved_mem_mib > 0);
    assert!(!r.keeper.pace(|p| p.may_end("shop")));
    std::fs::remove_dir_all(leaf).unwrap();
    r.round(true).await;
    assert!(r.plane().reserved_mem_mib > 0, "not hammered");
    tokio::time::sleep(Duration::from_secs(15)).await;
    r.round(true).await;
    assert_eq!(r.plane().reserved_mem_mib, 0);
}

/// Whatever way it comes to a boot, the lost disk is missed.
#[tokio::test]
async fn an_empty_disk_never_takes_a_lost_ones_place() {
    let r = rig();
    r.on().await;
    std::fs::remove_file(r.disk()).unwrap();
    r.store.revoke_mail("shop", "", 2).unwrap();
    r.round(true).await;
    r.store.approve_mail("shop", "", 3).unwrap();
    enable(&r.store);
    assert_eq!(r.plane().state, PlaneState::Starting);
    r.round(true).await;
    let plane = r.plane();
    assert_eq!(plane.state, PlaneState::Failed);
    assert!(plane.failure.unwrap().contains("is missing"));
}

#[tokio::test]
async fn a_project_over_its_bandwidth_waits_and_hasnt_failed() {
    let r = rig();
    r.block(true);
    let before = r.plane();
    r.round(true).await;
    assert_eq!(r.plane(), before);
    r.block(false);
    r.round(true).await;
    let failed = r.plane();
    assert_eq!(failed.state, PlaneState::Failed, "then it is tried");
    r.block(true);
    r.keeper.pace(|p| *p = Pace::default());
    r.round(true).await;
    assert_eq!(r.plane(), failed);
}

/// A project deleted while its mail VM's boot is at work: the deletion waits for the boot's end, and then
/// removes what that made.
#[tokio::test]
async fn a_deletion_during_a_boot_removes_what_it_made() {
    let r = rig();
    layer_plan::mail_layer_store(&r.dir.path().join("baselayers"), b"b", Some(b"m"), true);
    // Of no device: only root can make or free one.
    let alloc = json!({"project_id": "shop.mail", "ip": "192.0.2.2", "mac": "",
        "tap_device": crate::vm_test_host::NO_TAP});
    let alloc = serde_json::from_value(alloc).unwrap();
    r.store.save_vm_allocation(&alloc).unwrap();
    let (k, plane) = (r.keeper.clone(), r.plane());
    let boot = tokio::spawn(async move { boot::boot(&k, &plane).await });
    // The first thing it makes, before the image.
    while !r.disk().with_extension("mbx").exists() {
        assert!(!boot.is_finished());
        tokio::task::yield_now().await;
    }
    let locks = r.keeper.platform.lock().await.vm_locks.clone();
    assert!(locks.try_lock("shop.mail").is_none(), "nobody holds it");
    r.store.delete_project("shop").unwrap();
    r.store.delete_mailbox_plane("shop", 2).unwrap();
    // (Its slot, which has no TAP to show for it, stays for a retry.)
    let (booted, _) = tokio::join!(boot, stop::teardown(&r.keeper.platform, "shop"));
    let why = format!("{:#}", booted.unwrap().unwrap_err());
    assert!(why.contains("deleted meanwhile"), "{why}");
    assert!(!vm_paths::metadata_image(r.dir.path(), "shop.mail").exists());
    assert_eq!(r.vm().await, None);
}

/// A boot that gets the lock only after the project's deletion makes nothing, also if somebody has the
/// name and new mailboxes by then.
#[tokio::test]
async fn a_boot_after_the_deletion_makes_nothing() {
    for reused in [false, true] {
        let r = rig();
        layer_plan::mail_layer_store(&r.dir.path().join("baselayers"), b"b", Some(b"m"), true);
        let old = r.plane();
        r.store.delete_project("shop").unwrap();
        r.store.delete_mailbox_plane("shop", 2).unwrap();
        stop::teardown(&r.keeper.platform, "shop").await.unwrap();
        r.store.clear_project_tombstone("shop").unwrap();
        if reused {
            let project = json!({"id": "shop", "name": "shop", "tenant_id": "t1", "created_at": 3});
            let project = serde_json::from_value(project).unwrap();
            r.store.create_project(&project).unwrap();
            r.store.approve_mail("shop", "", 3).unwrap();
            assert_ne!(enable(&r.store).mbx_id, old.mbx_id);
        }
        boot::boot(&r.keeper, &old).await.unwrap_err();
        let disks = vm_paths::data_disks(r.dir.path(), VmRole::Mail);
        assert_eq!(std::fs::read_dir(disks).unwrap().count(), 0, "{reused}");
        assert!(!vm_paths::metadata_image(r.dir.path(), "shop.mail").exists());
        assert!(r.store.get_vm_allocation("shop.mail").unwrap().is_none());
        assert_eq!(r.vm().await, None);
        assert!(r.store.mail_vms_to_remove().unwrap().is_empty());
        if reused {
            assert!(!r.plane().vm_recorded, "the new one's isn't made either");
        }
    }
}

/// Layers whose source nobody said is published: `shop` is the operator's own. All that is asked of the
/// blobs is that they are there.
fn a_plan() -> layer_plan::LayerPlan {
    layer_plan::LayerPlan {
        layer_paths: vec!["/dev/zero".into(), "/dev/null".into()],
        runtime_layers: RuntimeLayers::new(),
    }
}

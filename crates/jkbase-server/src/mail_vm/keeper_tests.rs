use super::*;
use jkbase_control::store::PlaneEnable;
use serde_json::json;

struct Rig {
    dir: tempfile::TempDir,
    store: Store,
    keeper: Arc<Keeper>,
}

/// A project `shop` whose mailboxes were just enabled. No mail layer, so no boot can succeed.
fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("s.redb")).unwrap();
    let project = json!({"id": "shop", "name": "shop", "tenant_id": "t1", "created_at": 1});
    store
        .create_project(&serde_json::from_value(project).unwrap())
        .unwrap();
    store.approve_mail("shop", "", 1).unwrap();
    enable(&store);
    let mut plat = PlatformState::for_test(dir.path(), store.clone());
    plat.data_disk = Arc::new(crate::data_disk::DisksByRole::open(dir.path()).unwrap());
    let about = Platform {
        domain: "example.com".into(),
        source_url: Some("https://example.com/source".into()),
    };
    let keeper = Keeper::for_test(Arc::new(Mutex::new(plat)), dir.path(), about);
    Rig { dir, store, keeper }
}

fn enable(store: &Store) -> MailboxPlane {
    let share = u64::from(jkbase_common::mailbox::MAIL_VM_SHARE_MIB);
    match store.enable_mailboxes("shop", "t1", share, 1).unwrap() {
        PlaneEnable::Enabled(p) => p,
        other => panic!("{other:?}"),
    }
}

impl Rig {
    fn plane(&self) -> MailboxPlane {
        self.store.mailbox_plane("shop").unwrap().unwrap()
    }
    async fn round(&self, available: bool) {
        let mut steps = self.keeper.round(available).await;
        while steps.join_next().await.is_some() {}
    }
}

#[tokio::test]
async fn nothing_happens_while_mailboxes_are_off_in_the_build() {
    assert!(
        !available(),
        "then this test has to go, and the on-box pass be green"
    );
    let r = rig();
    let before = r.plane();
    r.round(available()).await;
    assert_eq!(r.plane(), before);
    let disks = vm_paths::data_disks(r.dir.path(), VmRole::Mail);
    assert_eq!(std::fs::read_dir(disks).unwrap().count(), 0);
    // And the loop itself ends at once.
    tokio::time::timeout(Duration::from_secs(5), run(r.keeper.clone()))
        .await
        .unwrap();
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
    r.keeper.notes.lock().unwrap().failures.clear();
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
    r.store.delete_mailbox_plane("shop", 2).unwrap();
    // Until what the old one left is gone nothing of the new one may be made; a budget for both.
    let share = u64::from(jkbase_common::mailbox::MAIL_VM_SHARE_MIB);
    let on = r
        .store
        .enable_mailboxes("shop", "t1", 2 * share, 3)
        .unwrap();
    assert!(matches!(on, PlaneEnable::Enabled(_)), "{on:?}");
    r.round(true).await;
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
        facts: false,
    };
    let facts = Differs {
        disk_grows: false,
        facts: true,
    };
    assert!(matches!(of("on", grows), Next::Again(_)));
    assert!(matches!(of("on", facts), Next::Again(_)));
    assert_eq!(
        next(true, Some(&plane("starting", false, 640)), same),
        Next::Remove
    );
    assert_eq!(next(false, None, same), Next::Nothing);
}

#[test]
fn retries_get_rarer_up_to_an_hour() {
    assert_eq!(retry_after(1), RETRY_FIRST);
    assert_eq!(retry_after(2), 2 * RETRY_FIRST);
    assert_eq!(retry_after(60), RETRY_MOST);
}

/// Other facts are found until the image has them, not only the first time it is looked at.
#[tokio::test]
async fn other_facts_are_noticed_until_the_image_has_them() {
    let r = rig();
    let plane = r.plane();
    let image = vm_paths::metadata_image(r.dir.path(), "shop.mail");
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    let stage = r.dir.path().join("stage");
    std::fs::create_dir(&stage).unwrap();
    let bake = |hostname: Option<&str>| {
        let mut facts = r.keeper.about.facts(&r.store, &plane).unwrap();
        if let Some(h) = hostname {
            facts.hostname = h.into();
        }
        let _ = std::fs::remove_file(&image);
        let json = serde_json::to_vec(&facts).unwrap();
        std::fs::write(stage.join("_mailbox.json"), json).unwrap();
        let class = jkbase_orch::host_io::IoClass::Service;
        jkbase_orch::build_image::build_ro_ext4_from_dir(&stage, &image, 1, class).unwrap();
    };
    let differ = || r.keeper.facts_differ(&r.store, r.dir.path(), &plane);
    bake(Some("old.example.com"));
    assert!(differ() && differ());
    bake(None);
    assert!(!differ());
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
    crate::teardown::handle_teardown("shop", &r.keeper.platform)
        .await
        .unwrap();
    assert!(disk.exists());

    // Its own goes at once, and the record when the keeper has cut the sessions.
    std::fs::write(disk.with_extension("mbx"), &old.mbx_id).unwrap();
    crate::teardown::handle_teardown("shop", &r.keeper.platform)
        .await
        .unwrap();
    assert!(!disk.exists());
    assert_eq!(r.store.mail_vms_to_remove().unwrap().len(), 1);
    r.round(true).await;
    assert!(r.store.mail_vms_to_remove().unwrap().is_empty());
}

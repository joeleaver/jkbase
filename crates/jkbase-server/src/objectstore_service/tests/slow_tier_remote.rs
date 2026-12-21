//! The slow tier's remote side as this PR sees it: early deletes into the owner's ledger (from
//! the engine's notice and the sweep's catch-up, once each) and the delete handover of a root's
//! remote segments.

use super::slow_tier::{Rig, rig};
use super::*;
use crate::objectstore_service::reap_orphan_roots;
use crate::objectstore_service::slow::handover::hand_over_root;
use jkbase_control::store::LedgerOwner;
use jkbase_objectstore::{ObjectStore, RemoteCopy, RemotePlacement, SegRef, new_segment_id};

const TARGETS: [&str; 2] = ["ovh-a", "ovh-b"];

/// Do the mover's job for `bucket/key` (whose bytes are `len` long): record a remote segment
/// with a copy in each target and swap the object onto it. Returns the segment id.
async fn move_to_remote(store: &ObjectStore, bucket: &str, key: &str, len: u64) -> String {
    let job = store
        .next_to_move(None, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.bucket == bucket && j.key == key)
        .expect("queued for the mover");
    let id = new_segment_id();
    let copies: Vec<RemoteCopy> = TARGETS
        .iter()
        .map(|t| RemoteCopy {
            target: t.to_string(),
            object_id: format!("{id}-{t}"),
            version_id: format!("v-{id}"),
            sealed_len: 0,
        })
        .collect();
    store.add_remote_pending(&id, len, &copies).await.unwrap();
    let expected: Vec<String> = job.segments.iter().map(|g| g.id.clone()).collect();
    let seg = SegRef {
        id: id.clone(),
        size: len,
        remote: Some(RemotePlacement {
            copies,
            written: now_secs(),
        }),
    };
    store
        .swap_to_remote(bucket, key, &expected, &[seg])
        .await
        .unwrap();
    id
}

fn early_deletes(rig: &Rig) -> u64 {
    charged(rig, LedgerOwner::Tenant("tenant-x"))
}

fn charged(rig: &Rig, owner: LedgerOwner<'_>) -> u64 {
    rig.svc
        .control
        .tenant_early_delete_bytes(owner, now_secs())
        .unwrap()
}

/// `proj` with one slow object of `len` bytes at `bkt/a`, moved to the remote tier.
async fn moved_object(rig: &Rig, len: usize) {
    assert_eq!(
        rig.put("/bkt/a", &"x".repeat(len), Some("STANDARD_IA"))
            .await
            .0,
        StatusCode::OK
    );
    let store = rig.svc.project_entry("proj").await.unwrap().store.clone();
    move_to_remote(&store, "bkt", "a", len as u64).await;
}

#[tokio::test]
async fn an_early_delete_is_charged_once_by_notice_and_catch_up() {
    let rig = rig("slow-ledger", 100, 0).await;
    assert_eq!(
        rig.put("/bkt/a", "1234567", Some("STANDARD_IA")).await.0,
        StatusCode::OK
    );
    move_to_remote(
        &rig.svc.project_entry("proj").await.unwrap().store,
        "bkt",
        "a",
        7,
    )
    .await;
    let (st, _) = rig
        .send(signed("DELETE", "/bkt/a", &rig.akid, &rig.secret, ""))
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    // The notice records off the async workers; wait for it.
    for _ in 0..100 {
        if early_deletes(&rig) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(early_deletes(&rig), 7);
    // The sweep re-reads the durable garbage rows: nothing counts twice, however often.
    rig.svc
        .sweep_all_stale_uploads(Duration::from_secs(3600))
        .await;
    rig.svc
        .sweep_all_stale_uploads(Duration::from_secs(3600))
        .await;
    assert_eq!(early_deletes(&rig), 7);
    // The tail still holds the budget: 93 of 100 bytes are left.
    assert_eq!(
        rig.put("/bkt/b", &"x".repeat(94), Some("STANDARD_IA"))
            .await
            .0,
        StatusCode::INSUFFICIENT_STORAGE
    );
    assert_eq!(
        rig.put("/bkt/b", &"x".repeat(93), Some("STANDARD_IA"))
            .await
            .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_sweep_alone_records_an_early_delete() {
    let rig = rig("slow-ledger-sweep", 100, 0).await;
    // A project this service has never opened, its slow object moved and deleted through a
    // store with no notice installed (as when a crash lands between the commit and the
    // notice): the durable garbage row is all there is to go by.
    mk_project(&rig.svc.control, "quiet", "tenant-x");
    let root = rig.dir.join("data/objectstore/quiet");
    let bare = ObjectStore::open(&root).unwrap();
    bare.create_bucket("bkt").await.unwrap();
    let opts = jkbase_objectstore::PutOptions {
        storage_class: jkbase_objectstore::StorageClass::StandardIa,
        ..Default::default()
    };
    bare.put_object_with("bkt", "a", &b"12345"[..], opts)
        .await
        .unwrap();
    move_to_remote(&bare, "bkt", "a", 5).await;
    bare.delete_object("bkt", "a").await.unwrap();
    drop(bare);
    assert_eq!(early_deletes(&rig), 0);
    rig.svc
        .sweep_all_stale_uploads(Duration::from_secs(3600))
        .await;
    assert_eq!(early_deletes(&rig), 5);
}

#[tokio::test]
async fn deleting_a_root_hands_its_remote_segments_over_first() {
    let rig = rig("slow-handover", 100, 0).await;
    assert_eq!(
        rig.put("/bkt/a", "1234", Some("STANDARD_IA")).await.0,
        StatusCode::OK
    );
    move_to_remote(
        &rig.svc.project_entry("proj").await.unwrap().store,
        "bkt",
        "a",
        4,
    )
    .await;
    let root = rig.dir.join("data/objectstore/proj");
    rig.svc.evict_now("proj").await;
    hand_over_root(
        &rig.svc.control,
        &rig.dir.join("data"),
        "proj",
        Some("tenant-x"),
    )
    .await
    .unwrap();
    assert!(!root.exists());
    for t in TARGETS {
        assert_eq!(
            rig.svc.control.remote_delete_pending(t).unwrap(),
            (1, 4),
            "{t}"
        );
    }
    // Its live slow object was deleted early: charged to the tenant.
    assert_eq!(early_deletes(&rig), 4);
    // A root already gone is done; again is harmless.
    hand_over_root(
        &rig.svc.control,
        &rig.dir.join("data"),
        "proj",
        Some("tenant-x"),
    )
    .await
    .unwrap();
    for t in TARGETS {
        assert_eq!(
            rig.svc.control.remote_delete_pending(t).unwrap(),
            (1, 4),
            "{t}"
        );
    }
}

#[tokio::test]
async fn a_root_whose_index_cant_be_read_is_kept() {
    let rig = rig("slow-handover-fail", 100, 0).await;
    let root = rig.dir.join("data/objectstore/broken");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".index.redb"), b"not a redb file").unwrap();
    let err = hand_over_root(&rig.svc.control, &rig.dir.join("data"), "broken", None)
        .await
        .unwrap_err();
    assert!(err.contains("kept"), "{err}");
    assert!(root.join(".index.redb").exists());
    // Never a path outside the per-project roots.
    assert!(
        hand_over_root(&rig.svc.control, &rig.dir.join("data"), "..", None)
            .await
            .is_err()
    );
    assert!(rig.dir.join("data/objectstore").exists());
}

/// The boot sweep leaves a tombstoned project's root to the delete's retry, which charges the
/// owner the tombstone names; a root no project or tombstone names is handed over as its own.
#[tokio::test]
async fn the_boot_sweep_leaves_a_tombstoned_root_to_its_delete() {
    let rig = rig("slow-boot-tomb", 100, 0).await;
    moved_object(&rig, 4).await;
    let data = rig.dir.join("data");
    let root = data.join("objectstore/proj");
    // Mid-delete: the row is gone, the tombstone names the tenant.
    rig.svc.control.tombstone_project("proj").unwrap().unwrap();
    rig.svc.evict_now("proj").await;
    let registered = |id: &str| matches!(rig.svc.control.get_project(id), Ok(Some(_)));
    reap_orphan_roots(&rig.svc.control, &data, registered).await;
    assert!(root.exists(), "kept for the delete's retry");
    assert_eq!(charged(&rig, LedgerOwner::Project("proj")), 0);
    assert_eq!(
        rig.svc.control.remote_delete_pending(TARGETS[0]).unwrap().0,
        0
    );
    // The retry's handover charges the tenant, once.
    let tenant = rig
        .svc
        .control
        .get_project_tombstone("proj")
        .unwrap()
        .unwrap()
        .tenant_id;
    hand_over_root(&rig.svc.control, &data, "proj", tenant.as_deref())
        .await
        .unwrap();
    assert!(!root.exists());
    assert_eq!(early_deletes(&rig), 4);
    assert_eq!(charged(&rig, LedgerOwner::Project("proj")), 0);

    // An orphan nobody names: handed over, charged to its own id.
    let orphan = ObjectStore::open(data.join("objectstore/stray")).unwrap();
    orphan.create_bucket("bkt").await.unwrap();
    let opts = jkbase_objectstore::PutOptions {
        storage_class: jkbase_objectstore::StorageClass::StandardIa,
        ..Default::default()
    };
    orphan
        .put_object_with("bkt", "a", &b"123"[..], opts)
        .await
        .unwrap();
    move_to_remote(&orphan, "bkt", "a", 3).await;
    tokio::task::spawn_blocking(move || drop(orphan))
        .await
        .unwrap();
    reap_orphan_roots(&rig.svc.control, &data, registered).await;
    assert!(!data.join("objectstore/stray").exists());
    assert_eq!(charged(&rig, LedgerOwner::Project("stray")), 3);
}

/// A handover whose queueing succeeded but whose removal failed keeps the root; the retry
/// queues and charges nothing twice, then removes it.
#[cfg(unix)]
#[tokio::test]
async fn a_handover_retried_after_a_failed_removal_counts_nothing_twice() {
    use std::os::unix::fs::PermissionsExt;
    let rig = rig("slow-handover-retry", 100, 0).await;
    moved_object(&rig, 4).await;
    let data = rig.dir.join("data");
    let root = data.join("objectstore/proj");
    rig.svc.evict_now("proj").await;
    // A root whose entries can't be unlinked: removal fails after the queueing.
    let mode = |m| std::fs::set_permissions(&root, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    let probe = root.join("probe");
    let blocked = std::fs::write(&probe, b"").is_err();
    if blocked {
        let err = hand_over_root(&rig.svc.control, &data, "proj", Some("tenant-x"))
            .await
            .unwrap_err();
        assert!(root.join(".index.redb").exists(), "{err}");
        for t in TARGETS {
            assert_eq!(
                rig.svc.control.remote_delete_pending(t).unwrap(),
                (1, 4),
                "{err}"
            );
        }
        assert_eq!(early_deletes(&rig), 4);
    } else {
        // Running as root: permissions don't block; the retry below still checks the rest.
        let _ = std::fs::remove_file(&probe);
    }
    mode(0o700);
    hand_over_root(&rig.svc.control, &data, "proj", Some("tenant-x"))
        .await
        .unwrap();
    assert!(!root.exists());
    for t in TARGETS {
        assert_eq!(rig.svc.control.remote_delete_pending(t).unwrap(), (1, 4));
    }
    assert_eq!(early_deletes(&rig), 4);
}

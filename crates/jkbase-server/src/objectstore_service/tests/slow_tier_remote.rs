//! The slow tier's remote side as this PR sees it: early deletes into the owner's ledger (from
//! the engine's notice and the sweep's catch-up, once each) and the delete handover of a root's
//! remote segments.

use super::slow_tier::{Rig, rig};
use super::*;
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
    rig.svc
        .control
        .tenant_early_delete_bytes(LedgerOwner::Tenant("tenant-x"), now_secs())
        .unwrap()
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
    rig.svc.invalidate("proj");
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

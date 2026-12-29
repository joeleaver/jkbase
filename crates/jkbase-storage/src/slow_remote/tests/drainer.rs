use super::*;
use crate::slow_remote::drainer::{drain_project, drain_queue};
use crate::slow_remote::now_secs;
use jkbase_control::store::{LedgerOwner, RemoteDeleteRequest};
use jkbase_objectstore::{RemoteCopy, new_segment_id};

/// An overwritten moved object: every version of each copy (a retried PUT's extra version
/// and a delete marker included) is deleted, the early delete is in the ledger, and the
/// garbage row is gone only after.
#[tokio::test]
async fn the_drainer_deletes_every_version_and_charges_the_ledger() {
    let r = rig("drain", 2).await;
    r.confirm_key();
    r.put_slow("k", b"first").await;
    r.move_all().await;
    let copies = r.live_copies().await;
    {
        let (i, key, _) = &copies[0];
        let mut st = r.s3[*i].state();
        st.put(key, b"stray".to_vec(), now_secs());
        st.delete_marker(key);
    }
    r.put_slow("k", b"second").await;
    assert_eq!(r.provider_versions(), 4);
    let owner = LedgerOwner::of(Some(TENANT), PROJECT);
    assert_eq!(
        r.control
            .tenant_early_delete_bytes(owner, now_secs())
            .unwrap(),
        0
    );

    let d = drain_project(
        &r.control, &r.gates, &r.targets, &r.stats, &r.store, PROJECT,
    )
    .await
    .unwrap();
    assert_eq!((d.deleted, d.left), (1, 0), "{d:?}");
    assert_eq!(r.provider_versions(), 0);
    assert!(r.store.all_remote_ids().await.unwrap().is_empty());
    assert_eq!(
        r.control
            .tenant_early_delete_bytes(owner, now_secs())
            .unwrap(),
        5,
        "charged before the row went"
    );
}

/// A copy that won't delete keeps its row (and the ledger isn't touched for it); the next
/// pass finishes.
#[tokio::test]
async fn a_failed_delete_keeps_the_row() {
    let r = rig("drain-fail", 2).await;
    r.confirm_key();
    r.put_slow("k", b"first").await;
    r.move_all().await;
    r.put_slow("k", b"second").await;
    r.s3[1].state().refuse_deletes = true;
    let d = drain_project(
        &r.control, &r.gates, &r.targets, &r.stats, &r.store, PROJECT,
    )
    .await
    .unwrap();
    assert_eq!((d.deleted, d.left), (0, 1), "{d:?}");
    assert_eq!(r.store.all_remote_ids().await.unwrap().len(), 1);
    r.s3[1].state().refuse_deletes = false;
    let d = drain_project(
        &r.control, &r.gates, &r.targets, &r.stats, &r.store, PROJECT,
    )
    .await
    .unwrap();
    assert_eq!(d.deleted, 1, "{d:?}");
    assert_eq!(r.provider_versions(), 0);
}

/// The crash case: a pending row written before its uploads, the uploads done (one twice,
/// plus a delete marker), and the process gone before it recorded any version. After a
/// restart the row is garbage with no version, and the drainer deletes by name: every
/// version of every copy.
#[tokio::test]
async fn a_crash_before_versions_are_recorded_leaks_nothing() {
    let r = rig("drain-crash", 2).await;
    let id = new_segment_id();
    let copies: Vec<RemoteCopy> = r
        .targets
        .targets()
        .iter()
        .map(|t| RemoteCopy {
            target: t.name.clone(),
            object_id: jkbase_seal::ObjectId::random().to_hex(),
            version_id: String::new(),
            sealed_len: 21,
        })
        .collect();
    r.store.add_remote_pending(&id, 5, &copies).await.unwrap();
    for (f, c) in r.s3.iter().zip(&copies) {
        let key = crate::slow_remote::remote_key(&c.object_id).unwrap();
        let mut st = f.state();
        st.put(&key, vec![0; 21], now_secs());
        st.put(&key, vec![1; 21], now_secs());
        st.delete_marker(&key);
    }
    assert_eq!(r.provider_versions(), 6);

    // Restart: the store is reopened from disk. (The sweep turns a pending row older than
    // the engine's orphan age into garbage; the engine's own test covers that aging.)
    let root = r.dir.join("objectstore").join(PROJECT);
    let Rig { store, .. } = &r;
    let reopened = ObjectStore::open(&root).unwrap();
    drop(reopened);
    assert!(store.discard_remote_pending(&id).await.unwrap());
    let d = drain_project(&r.control, &r.gates, &r.targets, &r.stats, store, PROJECT)
        .await
        .unwrap();
    assert_eq!(d.deleted, 1, "{d:?}");
    assert_eq!(r.provider_versions(), 0);
}

/// The control store's queue (deleted projects, orphans): an entry is deleted by name, a name
/// already gone counts as deleted, and a refused delete stays queued with its error.
#[tokio::test]
async fn the_queue_drains_by_name_and_keeps_failures() {
    let r = rig("drain-queue", 2).await;
    let (a, gone) = (
        jkbase_seal::ObjectId::random().to_hex(),
        jkbase_seal::ObjectId::random().to_hex(),
    );
    let key_a = crate::slow_remote::remote_key(&a).unwrap();
    for f in &r.s3 {
        let mut st = f.state();
        st.put(&key_a, vec![0; 3], now_secs());
        st.delete_marker(&key_a);
    }
    let reqs: Vec<RemoteDeleteRequest<'_>> = ["use", "usw"]
        .iter()
        .flat_map(|t| {
            [&a, &gone].into_iter().map(move |o| RemoteDeleteRequest {
                target: t,
                object: o,
                bytes: 3,
                project_id: PROJECT,
                tenant_id: Some(TENANT),
            })
        })
        .collect();
    r.control.enqueue_remote_deletes(&reqs, now_secs()).unwrap();
    r.s3[1].state().refuse_deletes = true;
    let d = drain_queue(&r.control, &r.targets, &r.stats).await.unwrap();
    // At `usw` the name already gone needs no delete; the one still there is refused.
    assert_eq!((d.deleted, d.left), (3, 1), "{d:?}");
    assert_eq!(r.s3[0].state().versions(), 0);
    assert_eq!(r.control.remote_delete_pending("use").unwrap().0, 0);
    assert_eq!(r.control.remote_delete_pending("usw").unwrap().0, 1);
}

/// Copies of a move that never swapped in are deleted but charged to no one: a failed move
/// (retried every pass through an outage) and one lost to the customer's own overwrite. The
/// sweep's catch-up and the drainer's own charge both pass them over.
#[tokio::test]
async fn copies_of_a_move_that_never_swapped_in_are_never_charged() {
    let r = rig("drain-never-live", 2).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.s3[1].state().refuse_puts = true;
    for _ in 0..3 {
        assert_eq!(r.move_all().await.failed, 1);
    }
    r.s3[1].state().refuse_puts = false;
    // Lost to an overwrite mid-upload.
    let (arrived, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    r.s3[1].state().hold_put = Some((arrived.clone(), release.clone()));
    let (rep, ()) = tokio::join!(r.move_all(), async {
        arrived.notified().await;
        r.put_slow("k", b"newer").await;
        release.notify_one();
    });
    assert_eq!(rep.changed, 1, "{rep:?}");
    let owner = LedgerOwner::of(Some(TENANT), PROJECT);
    let charged = crate::objectstore_service::slow::ledger::catch_up(
        &r.control,
        &r.store,
        PROJECT,
        Some(TENANT),
    )
    .await
    .unwrap();
    assert_eq!(charged, 0);
    let d = drain_project(
        &r.control, &r.gates, &r.targets, &r.stats, &r.store, PROJECT,
    )
    .await
    .unwrap();
    assert_eq!((d.deleted, d.left), (4, 0), "{d:?}");
    assert_eq!(r.provider_versions(), 0);
    assert_eq!(
        r.control
            .tenant_early_delete_bytes(owner, now_secs())
            .unwrap(),
        0
    );
}

//! Project delete vs. an in-flight upload (P0-DEL-1): a PUT authorized before the delete must
//! not be able to write after the delete reaped the store — by then, possibly the next owner's.

use super::*;
use axum::body::Bytes;
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::{Project, ProjectState};

#[tokio::test]
async fn delete_drains_an_in_flight_upload_before_the_root_is_reaped() {
    let dir = tmp("delete-race");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let k = store.create_access_key("proj", "tenant-x", "t").unwrap();
    let (akid, secret) = (k.access_key_id.clone(), k.secret_key.clone());
    let gates = Arc::new(ProjectWriteGates::default());
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store.clone(),
        "storage.test".to_string(),
        gates.clone(),
    ));
    let app = svc.clone().into_router();
    let (st, _) = status_body(
        app.clone()
            .oneshot(signed("PUT", "/bkt", &akid, &secret, ""))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // An authorized PUT whose body arrives slowly: half now, the rest later.
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|b| (Ok::<_, std::io::Error>(b), rx))
    });
    let mut req = signed("PUT", "/bkt/obj", &akid, &secret, "");
    *req.body_mut() = Body::from_stream(stream);
    req.headers_mut()
        .insert("content-length", HeaderValue::from_static("8"));
    tx.send(Bytes::from_static(b"tena")).await.unwrap();
    let put = tokio::spawn(app.clone().oneshot(req));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!put.is_finished(), "the PUT should be waiting for its body");

    // Delete: tombstone, then drain the write gate. The upload is aborted rather than waited
    // for, and is over before the drain is granted.
    store.tombstone_project("proj").unwrap().unwrap();
    let drained = tokio::time::timeout(
        Duration::from_secs(5),
        gates.drain("proj", Duration::from_secs(5)),
    )
    .await
    .expect("drain hung")
    .expect("drain timed out");
    assert!(put.is_finished(), "the drain was granted while the upload was still in flight");
    let (st, _) = status_body(put.await.unwrap().unwrap()).await;
    assert!(!st.is_success(), "the aborted upload reported {st}");

    // Under the drain: evict + reap the root, then free the id and hand it to another tenant.
    svc.invalidate("proj");
    std::fs::remove_dir_all(dir.join("data/objectstore/proj")).unwrap();
    store.clear_project_tombstone("proj").unwrap();
    drop(drained);
    store
        .create_project(&Project {
            id: "proj".into(),
            name: "proj".into(),
            tenant_id: Some("tenant-y".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        })
        .unwrap();

    // The stalled client sends the rest: nothing is listening any more.
    let _ = tx.send(Bytes::from_static(b"nt-x")).await;
    // The old tenant's key no longer opens the project, and the new owner's store is empty.
    let (st, _) = status_body(
        app.clone()
            .oneshot(signed("GET", "/bkt/obj", &akid, &secret, ""))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert!(!dir.join("data/objectstore/proj").exists());
    let k2 = store.create_access_key("proj", "tenant-y", "t").unwrap();
    let (st, _) = status_body(
        app.oneshot(signed("GET", "/bkt/obj", &k2.access_key_id, &k2.secret_key, ""))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

/// A request that resolves the project only after a delete began waits at the gate, then fails
/// its ownership check — it never reopens (and so recreates) the reaped root.
#[tokio::test]
async fn a_request_arriving_mid_delete_never_recreates_the_root() {
    let dir = tmp("delete-race-late");
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    let k = store.create_access_key("proj", "tenant-x", "t").unwrap();
    let gates = Arc::new(ProjectWriteGates::default());
    let svc = Arc::new(ObjectStoreService::new(
        dir.join("data"),
        store.clone(),
        "storage.test".to_string(),
        gates.clone(),
    ));
    let app = svc.into_router();

    let drained = gates.drain("proj", Duration::from_secs(1)).await.unwrap();
    let req = signed("PUT", "/bkt", &k.access_key_id, &k.secret_key, "");
    let late = tokio::spawn(app.oneshot(req));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!late.is_finished(), "a request got past a drained gate");
    // The delete commits (tombstone) and reaps while the request waits.
    store.tombstone_project("proj").unwrap().unwrap();
    drop(drained);
    let (st, _) = status_body(late.await.unwrap().unwrap()).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert!(!dir.join("data/objectstore/proj").exists());
}

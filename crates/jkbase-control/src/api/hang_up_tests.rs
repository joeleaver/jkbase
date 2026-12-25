//! A client that hangs up mid-deploy: the work goes on under the deploy lock, and a refusal is still
//! undone.

use super::*;
use crate::store::{ProjectState, Store};
use tokio::sync::Notify;
use tower::ServiceExt;

#[tokio::test]
async fn a_refused_deploy_is_undone_after_the_client_hung_up() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    store
        .create_tenant(&Tenant {
            id: "t1".into(),
            email: "t1@example.com".into(),
            password_hash: None,
            created_at: 0,
        })
        .unwrap();
    let token = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: "t1".into(),
            name: "default".into(),
            token_hash: auth::hash_token(&token).unwrap(),
            created_at: 0,
        })
        .unwrap();
    store
        .create_project(&Project {
            id: "app".into(),
            name: "app".into(),
            tenant_id: Some("t1".into()),
            current_version: Some(1),
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    let hosting = dir.path().join("hosting");
    let app_dir = hosting.join("app");
    let v1 = app_dir.join("deployments/v1");
    std::fs::create_dir_all(&v1).unwrap();
    std::os::unix::fs::symlink(&v1, app_dir.join("live")).unwrap();

    let (running, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let mut state = AppState::new(store, LogStore::new(dir.path().join("logs")), hosting);
    let (r, g) = (running.clone(), go_on.clone());
    state.deploy_callback = Some(Box::new(move |_, _, _| {
        let (r, g) = (r.clone(), g.clone());
        Box::pin(async move {
            r.notify_one();
            g.notified().await;
            Err(DeployRefused("busy (test)".into()).into())
        })
    }));
    let state = Arc::new(state);

    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    let mut header = tar::Header::new_gnu();
    header.set_size(2);
    header.set_mode(0o644);
    tar.append_data(&mut header, "index.html", &b"v2"[..])
        .unwrap();
    let body = tar.into_inner().unwrap().finish().unwrap();
    let req = Request::post("/projects/app/deploy")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body))
        .unwrap();
    let request = router(state.clone(), "jkbase.test".into()).oneshot(req);
    tokio::select! {
        r = request => panic!("answered: {:?}", r.unwrap().status()),
        () = running.notified() => {} // the client hangs up here
    }
    let live = || std::fs::canonicalize(app_dir.join("live")).unwrap();
    assert_ne!(
        live(),
        v1.canonicalize().unwrap(),
        "swapped before the callback"
    );
    assert!(
        matches!(
            DeployLockGuard::try_acquire(&state, "app", "t1"),
            Err(LockRefused::Busy)
        ),
        "the deploy lock went with the client"
    );

    go_on.notify_one();
    for _ in 0..500 {
        if DeployLockGuard::try_acquire(&state, "app", "t1").is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        live(),
        v1.canonicalize().unwrap(),
        "the old version is live"
    );
    let project = state.store.get_project("app").unwrap().unwrap();
    assert_eq!(project.current_version, Some(1));
}

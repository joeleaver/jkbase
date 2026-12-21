//! Which deployment a project serves (static-edge design, Part A "Which version"): recorded at
//! the activation's COMMIT POINT — when the deploy callback signals it is past its last refusal
//! and about to tear down the old VM — never at the `live` swap, which a refusal reverts.
//! Covered here:
//!   1. a deploy refused before the commit point (precheck or callback) writes nothing;
//!   2. a committed deploy writes, at the commit point, before the new VM is up;
//!   3. a rollback writes, with a fresh deployment id;
//!   4. a new VM that fails to boot after the commit keeps the entry on the new version;
//!   5. delete drops the entry, and the slug's next owner gets a fresh id (its versions restart);
//!   6. after a restart, the table is rebuilt from the store;
//!   7. from the `live` swap to the commit point there is no entry, so a restart there rebuilds
//!      none for the version `live` left, and a refusal puts the withdrawn entry back;
//!   8. a callback that never fires its handle commits when it returns (unless refused);
//!   9. a refusal after the commit point leaves the activation, and its entry, standing.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use jkbase_control::api::{
    AppState, DeployCommit, DeployRefused, ServedDeployment, ServedDeployments,
    rebuild_served_deployments, router,
};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store};
use tower::ServiceExt;

/// Marker making the fake precheck refuse a tree.
const REFUSE: &str = "REFUSE";
/// Marker making the fake deploy callback refuse (before its commit point).
const CB_REFUSE: &str = "CB_REFUSE";
/// Marker making the fake deploy callback fail past its commit point (the new VM doesn't boot).
const CB_FAIL: &str = "CB_FAIL";
/// Marker making the fake deploy callback drop its handle without firing it.
const CB_NO_COMMIT: &str = "CB_NO_COMMIT";
/// Marker making the fake deploy callback refuse AFTER its commit point (a contract breach).
const CB_REFUSE_AFTER: &str = "CB_REFUSE_AFTER";

/// What the fake deploy callback saw in the store around its commit point.
#[derive(Debug, Clone)]
struct Observed {
    version: u64,
    /// The stored entry just before `commit()`.
    before: Option<ServedDeployment>,
    /// The table's entry just before `commit()`.
    table_before: Option<ServedDeployment>,
    /// What a restart just before `commit()` would rebuild for the project.
    rebuilt_before: Option<ServedDeployment>,
    /// The stored entry once `commit()` had been acted on, still inside the callback (before
    /// "boot").
    at_commit: Option<ServedDeployment>,
}

struct Harness {
    app: Router,
    store: Store,
    table: ServedDeployments,
    base: PathBuf,
    token: String,
    observed: Arc<Mutex<Vec<Observed>>>,
}

fn tenant(store: &Store, id: &str) -> String {
    store
        .create_tenant(&auth::Tenant {
            id: id.to_string(),
            email: format!("{id}@example.com"),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let raw = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: id.to_string(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&raw).unwrap(),
            created_at: 1,
        })
        .unwrap();
    raw
}

fn temp_base(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("jkbase-served-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("data").join("hosting")).unwrap();
    base
}

/// The control app over the store at `base/db.redb`, with a precheck and a deploy callback that
/// behave like the server's: refusals before `commit()`, boot failures after it.
fn app(
    base: &std::path::Path,
    store: Store,
    table: ServedDeployments,
) -> (Router, Arc<Mutex<Vec<Observed>>>) {
    let deploy_dir = base.join("data").join("hosting");
    let mut state = AppState::new(
        store.clone(),
        LogStore::new(base.join("logs")),
        deploy_dir.clone(),
    );
    state.served_deployments = table.clone();
    state.deploy_precheck_callback = Some(Box::new(|_id: String, dir: PathBuf| {
        Box::pin(async move {
            if dir.join(REFUSE).exists() {
                anyhow::bail!("refused by precheck (test)");
            }
            Ok(())
        })
    }));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let obs = observed.clone();
    state.deploy_callback = Some(Box::new(
        move |id: String, version: u64, commit: DeployCommit| {
            let live = deploy_dir.join(&id).join("live");
            let store = store.clone();
            let table = table.clone();
            let obs = obs.clone();
            Box::pin(async move {
                if live.join(CB_REFUSE).exists() {
                    return Err(DeployRefused("owner host changed (test)".to_string()).into());
                }
                if live.join(CB_NO_COMMIT).exists() {
                    drop(commit);
                    if live.join(CB_FAIL).exists() {
                        anyhow::bail!("VM failed to boot (test)");
                    }
                    return Ok(());
                }
                let before = store.get_served_deployment(&id).unwrap();
                let table_before = table.get(&id);
                let restarted = ServedDeployments::default();
                rebuild_served_deployments(&store, &restarted).unwrap();
                let rebuilt_before = restarted.get(&id);
                commit.commit();
                // The control plane records the entry while this callback is still running.
                let at_commit = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let e = store.get_served_deployment(&id).unwrap();
                        if e.as_ref()
                            .is_some_and(|e| e.version == version && Some(e) != before.as_ref())
                        {
                            return e;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .ok()
                .flatten();
                obs.lock().unwrap().push(Observed {
                    version,
                    before,
                    table_before,
                    rebuilt_before,
                    at_commit,
                });
                if live.join(CB_REFUSE_AFTER).exists() {
                    return Err(DeployRefused("refused after commit (test)".to_string()).into());
                }
                if live.join(CB_FAIL).exists() {
                    anyhow::bail!("VM failed to boot (test)");
                }
                Ok(())
            })
        },
    ));
    (router(Arc::new(state), "jkbase.app".to_string()), observed)
}

fn spawn(tag: &str) -> Harness {
    let base = temp_base(tag);
    let store = Store::open(&base.join("db.redb")).unwrap();
    let token = tenant(&store, "tenant-1");
    store
        .create_project(&Project {
            id: "app".to_string(),
            name: "app".to_string(),
            tenant_id: Some("tenant-1".to_string()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    let table = ServedDeployments::default();
    let (app, observed) = app(&base, store.clone(), table.clone());
    Harness {
        app,
        store,
        table,
        base,
        token,
        observed,
    }
}

/// A gzipped artifact tarball holding `files` (name → contents).
fn artifact(files: &[(&str, &str)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for (name, body) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, name, body.as_bytes()).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

impl Harness {
    async fn call(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Body,
        json: bool,
    ) -> StatusCode {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"));
        if json {
            req = req.header("content-type", "application/json");
        }
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        resp.status()
    }

    async fn deploy_as(&self, token: &str, files: &[(&str, &str)]) -> StatusCode {
        self.call(
            token,
            "POST",
            "/projects/app/deploy",
            Body::from(artifact(files)),
            false,
        )
        .await
    }

    async fn deploy(&self, files: &[(&str, &str)]) -> StatusCode {
        self.deploy_as(&self.token, files).await
    }

    async fn rollback(&self, version: u64) -> StatusCode {
        let body = serde_json::json!({ "version": version }).to_string();
        self.call(
            &self.token,
            "POST",
            "/projects/app/rollback",
            Body::from(body),
            true,
        )
        .await
    }

    /// The stored entry, checked against the in-memory table.
    fn served(&self) -> Option<ServedDeployment> {
        let stored = self.store.get_served_deployment("app").unwrap();
        assert_eq!(self.table.get("app"), stored, "table and store disagree");
        stored
    }

    fn observed(&self) -> Vec<Observed> {
        self.observed.lock().unwrap().clone()
    }
}

#[tokio::test]
async fn a_deploy_refused_before_the_commit_point_writes_nothing() {
    let h = spawn("refused");

    // Refused by the precheck (before the swap), and by the callback (after the swap, before
    // the commit point): neither leaves an entry.
    assert_eq!(
        h.deploy(&[("index.html", "v1"), (REFUSE, "")]).await,
        StatusCode::CONFLICT
    );
    assert_eq!(h.served(), None);
    assert_eq!(
        h.deploy(&[("index.html", "v2"), (CB_REFUSE, "")]).await,
        StatusCode::CONFLICT
    );
    assert_eq!(h.served(), None);
    assert!(
        h.observed().is_empty(),
        "the callback never reached its commit point"
    );

    // Once a version is served, a refused deploy leaves THAT entry as it was.
    assert_eq!(h.deploy(&[("index.html", "v3")]).await, StatusCode::OK);
    let served = h.served().expect("committed");
    assert_eq!(
        h.deploy(&[("index.html", "v4"), (CB_REFUSE, "")]).await,
        StatusCode::CONFLICT
    );
    assert_eq!(
        h.deploy(&[("index.html", "v5"), (REFUSE, "")]).await,
        StatusCode::CONFLICT
    );
    assert_eq!(h.served(), Some(served), "untouched by the refusals");
}

#[tokio::test]
async fn a_committed_deploy_writes_at_the_commit_point() {
    let h = spawn("committed");
    assert_eq!(h.deploy(&[("index.html", "v1")]).await, StatusCode::OK);
    let v1 = h.served().expect("committed deploy writes");
    assert_eq!(v1.version, 1);
    assert_eq!(v1.deployment_id.len(), 32, "128 random bits, hex");
    assert!(v1.activated_at > 0);

    assert_eq!(h.deploy(&[("index.html", "v2")]).await, StatusCode::OK);
    let v2 = h.served().unwrap();
    assert_eq!(v2.version, 2);
    assert_ne!(v2.deployment_id, v1.deployment_id);

    // Written while the callback ran: absent just before `commit()` (v1's entry was withdrawn
    // before `live` moved to v2), on the new version right after it, before the (fake) boot
    // finished.
    let seen = h.observed();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].before, None);
    assert_eq!(seen[0].at_commit, Some(v1.clone()));
    assert_eq!(seen[1].before, None, "withdrawn before the swap");
    assert_eq!(seen[1].at_commit, Some(v2));
}

#[tokio::test]
async fn a_rollback_writes_with_a_fresh_deployment_id() {
    let h = spawn("rollback");
    assert_eq!(h.deploy(&[("index.html", "v1")]).await, StatusCode::OK);
    let v1 = h.served().unwrap();
    assert_eq!(h.deploy(&[("index.html", "v2")]).await, StatusCode::OK);

    assert_eq!(h.rollback(1).await, StatusCode::OK);
    let back = h.served().expect("rollback writes");
    assert_eq!(back.version, 1);
    assert_ne!(
        back.deployment_id, v1.deployment_id,
        "each activation gets its own id"
    );
    assert!(back.activated_at >= v1.activated_at);
    let last = h.observed().pop().unwrap();
    assert_eq!(last.version, 1);
    assert_eq!(
        last.at_commit,
        Some(back.clone()),
        "recorded at the commit point"
    );

    // A rollback refused by the callback writes nothing.
    std::fs::write(
        h.base
            .join("data/hosting/app/deployments/v2")
            .join(CB_REFUSE),
        "",
    )
    .unwrap();
    assert_eq!(h.rollback(2).await, StatusCode::CONFLICT);
    assert_eq!(h.served(), Some(back));
}

#[tokio::test]
async fn a_new_vm_failing_to_boot_after_the_commit_keeps_the_new_version() {
    let h = spawn("boot-fail");
    assert_eq!(h.deploy(&[("index.html", "v1")]).await, StatusCode::OK);
    let v1 = h.served().unwrap();

    assert_eq!(
        h.deploy(&[("index.html", "v2"), (CB_FAIL, "")]).await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let after = h.served().expect("still served");
    assert_eq!(after.version, 2, "on the new version, as `live` is");
    assert_ne!(after.deployment_id, v1.deployment_id);
    let project = h.store.get_project("app").unwrap().unwrap();
    assert_eq!(project.current_version, Some(2));
}

#[tokio::test]
async fn delete_then_recreate_gets_a_fresh_deployment_id() {
    let h = spawn("delete");
    assert_eq!(
        h.deploy(&[("index.html", "tenant-1")]).await,
        StatusCode::OK
    );
    let old = h.served().unwrap();

    assert_eq!(
        h.call(&h.token, "DELETE", "/projects/app", Body::empty(), false)
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(h.served(), None, "delete drops the entry");

    // Another tenant claims the slug; its version counter restarts at 1, its id does not repeat.
    let other = tenant(&h.store, "tenant-2");
    let body = serde_json::json!({ "name": "app" }).to_string();
    let created = h
        .call(&other, "POST", "/projects", Body::from(body), true)
        .await;
    assert!(created.is_success(), "{created}");
    assert_eq!(
        h.served(),
        None,
        "a fresh project serves nothing until it deploys"
    );
    assert_eq!(
        h.deploy_as(&other, &[("index.html", "tenant-2")]).await,
        StatusCode::OK
    );
    let new = h.served().unwrap();
    assert_eq!(
        new.version, old.version,
        "the version number alone would collide"
    );
    assert_ne!(new.deployment_id, old.deployment_id);
}

#[tokio::test]
async fn after_a_restart_the_table_is_rebuilt_from_the_store() {
    let h = spawn("restart");
    assert_eq!(h.deploy(&[("index.html", "v1")]).await, StatusCode::OK);
    assert_eq!(h.deploy(&[("index.html", "v2")]).await, StatusCode::OK);
    let served = h.served().unwrap();
    let base = h.base.clone();
    drop(h); // the old process's store handle, app and table go away

    let store = Store::open(&base.join("db.redb")).unwrap();
    let table = ServedDeployments::default();
    assert_eq!(rebuild_served_deployments(&store, &table).unwrap(), 1);
    assert_eq!(table.get("app"), Some(served.clone()));

    // A project marked needs-redeploy loses its entry with that write, so a rebuild skips it.
    let mut p = store.get_project("app").unwrap().unwrap();
    p.state = ProjectState::NeedsRedeploy;
    store.update_project(&p).unwrap();
    assert_eq!(store.get_served_deployment("app").unwrap(), None);
    assert_eq!(rebuild_served_deployments(&store, &table).unwrap(), 0);
    assert_eq!(table.get("app"), None);
}

/// Review (PR #191): the swap and `current_version = N` land before the commit point, and the
/// callback may wait ~80 s there. An entry still on N-1 through that window would be rebuilt by
/// a restart beside a `live` on N. It is withdrawn before the swap; a refusal puts it back.
#[tokio::test]
async fn between_the_swap_and_the_commit_point_there_is_no_entry() {
    let h = spawn("window");
    assert_eq!(h.deploy(&[("index.html", "v1")]).await, StatusCode::OK);
    let v1 = h.served().unwrap();
    assert_eq!(h.deploy(&[("index.html", "v2")]).await, StatusCode::OK);
    let seen = h.observed().pop().unwrap();
    assert_eq!(seen.version, 2);
    assert_eq!(seen.before, None, "store: withdrawn before the swap");
    assert_eq!(seen.table_before, None, "table: withdrawn with it");
    assert_eq!(
        seen.rebuilt_before, None,
        "a restart in the window rebuilds nothing"
    );

    // Same for a rollback.
    assert_eq!(h.rollback(1).await, StatusCode::OK);
    let seen = h.observed().pop().unwrap();
    assert_eq!(
        (seen.version, seen.before, seen.table_before),
        (1, None, None)
    );
    assert_eq!(seen.rebuilt_before, None);
    let back = h.served().unwrap();
    assert_ne!(back.deployment_id, v1.deployment_id);

    // A refusal before the commit point restores `live`, then the withdrawn entry, unchanged.
    assert_eq!(
        h.deploy(&[("index.html", "v3"), (CB_REFUSE, "")]).await,
        StatusCode::CONFLICT
    );
    assert_eq!(h.served(), Some(back.clone()));
    let project = h.store.get_project("app").unwrap().unwrap();
    assert_eq!(project.current_version, Some(back.version), "as `live`");
}

/// The fallback: a callback that never fires its handle has committed when it returns `Ok` or
/// any error but a refusal (it is past teardown), so the entry is written then.
#[tokio::test]
async fn a_callback_that_never_fires_the_handle_commits_on_return() {
    let h = spawn("no-commit");
    assert_eq!(
        h.deploy(&[("index.html", "v1"), (CB_NO_COMMIT, "")]).await,
        StatusCode::OK
    );
    assert_eq!(h.served().expect("committed on Ok").version, 1);

    assert_eq!(
        h.deploy(&[("index.html", "v2"), (CB_NO_COMMIT, ""), (CB_FAIL, "")])
            .await,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        h.served()
            .expect("committed on a non-refusal error")
            .version,
        2,
        "on the new version, as `live` is"
    );
    assert!(h.observed().is_empty(), "the handle never fired");
}

/// A refusal after the commit point breaks the callback's contract; the activation stands (the
/// old VM may be gone), so `live`, `current_version` and the entry all stay on the new version.
#[tokio::test]
async fn a_refusal_after_the_commit_point_leaves_the_activation_standing() {
    let h = spawn("refuse-after");
    assert_eq!(h.deploy(&[("index.html", "v1")]).await, StatusCode::OK);
    let v1 = h.served().unwrap();
    assert_eq!(
        h.deploy(&[("index.html", "v2"), (CB_REFUSE_AFTER, "")])
            .await,
        StatusCode::CONFLICT
    );
    let after = h.served().expect("committed");
    assert_eq!(after.version, 2);
    assert_ne!(after.deployment_id, v1.deployment_id);
    let project = h.store.get_project("app").unwrap().unwrap();
    assert_eq!(project.current_version, Some(2));
    let live = std::fs::read_link(h.base.join("data/hosting/app/live")).unwrap();
    assert!(live.ends_with("v2"), "{}", live.display());
}

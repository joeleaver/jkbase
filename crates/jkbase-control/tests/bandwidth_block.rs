//! While a project is over its monthly bandwidth cap, nothing that would start one of its VMs goes
//! ahead, or leaves a trace; the rest of its API answers as ever. (A `git push`: `git_push.rs`.)

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jkbase_control::api::{AppState, BuildContext, DbQueryOp, DeployCommit, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{
    BackupStatus, BuildPhase, Project, ProjectState, Store, month_start_epoch,
};
use reqwest::Method;
use serde_json::{Value, json};

const ADMIN: &str = "admin-secret-for-this-test";
const TOLD: &str = "this project is over its monthly bandwidth limit";

/// When the block begins, for a deploy that is running by then.
#[derive(Clone, Copy, PartialEq)]
enum Blocks {
    Never,
    WhileBuilding,
    /// Past the deploy's commit point.
    OnceDeployed,
    /// Not at all, but the way back to v1 or v2 is refused once v3 runs.
    NeverAndNoWayBack,
}

struct Harness {
    addr: std::net::SocketAddr,
    token: String,
    store: Store,
    /// What the server was asked to run, in order.
    ran: Arc<Mutex<Vec<&'static str>>>,
    project_dir: PathBuf,
    _dir: tempfile::TempDir,
}

/// Over a cap of 1 byte, and the metering tick has seen it.
fn block(store: &Store) {
    let now = auth::timestamp();
    let hour = now / 3600 * 3600;
    store.add_usage("app", hour, 0, 100, 0, 0, 60).unwrap();
    let mut limits = store.get_quota("app").unwrap();
    limits.bandwidth_bytes_per_month = 1;
    store.set_quota("app", &limits).unwrap();
    assert!(store.update_bandwidth_block("app", now).unwrap());
}

/// Project `app`, on v2 of two deployments with a managed database, and a backup `whole` of it.
async fn spawn(blocks: Blocks) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    let deploy_dir = dir.path().join("data").join("hosting");
    let project_dir = deploy_dir.join("app");
    for v in ["v1", "v2"] {
        let tree = project_dir.join("deployments").join(v);
        std::fs::create_dir_all(tree.join("_database")).unwrap();
        std::fs::write(tree.join("_database.json"), r#"{"engine":"rhypedb"}"#).unwrap();
        std::fs::write(tree.join("_database/schema.rhype"), "old").unwrap();
    }
    std::os::unix::fs::symlink(project_dir.join("deployments/v2"), project_dir.join("live"))
        .unwrap();
    store
        .create_tenant(&auth::Tenant {
            id: "t".to_string(),
            email: "t@example.com".to_string(),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let token = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: "t".to_string(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&token).unwrap(),
            created_at: 1,
        })
        .unwrap();
    store
        .create_project(&Project {
            id: "app".to_string(),
            name: "app".to_string(),
            tenant_id: Some("t".to_string()),
            current_version: Some(2),
            state: ProjectState::Hibernated,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    store
        .create_db_backup("app", "t", "whole", "app/whole.tar")
        .unwrap();
    store
        .set_db_backup_status("app", "whole", BackupStatus::Complete, 1, "")
        .unwrap();
    store.mint_db_admin_token("app").unwrap();

    let ran = Arc::new(Mutex::new(Vec::new()));
    let mut state = AppState::new(
        store.clone(),
        LogStore::new(dir.path().join("logs")),
        deploy_dir.clone(),
    );
    state.admin_token = Some(ADMIN.to_string());
    let (runs, st) = (ran.clone(), store.clone());
    state.deploy_callback = Some(Box::new(move |_, _, commit: DeployCommit| {
        runs.lock().unwrap().push("deploy");
        commit.commit();
        if blocks == Blocks::OnceDeployed {
            block(&st);
        }
        Box::pin(async { Ok(()) })
    }));
    if blocks == Blocks::NeverAndNoWayBack {
        state.deploy_precheck_callback = Some(Box::new(|_, tree: PathBuf| {
            let back = !tree.ends_with("v3");
            Box::pin(async move {
                anyhow::ensure!(!back, "no way back");
                Ok(())
            })
        }));
    }
    let (runs, st) = (ran.clone(), store.clone());
    state.build_callback = Some(Arc::new(move |_: BuildContext| {
        runs.lock().unwrap().push("build");
        if blocks == Blocks::WhileBuilding {
            block(&st);
        }
        let staged = deploy_dir.join("app").join(".staging-build");
        std::fs::create_dir_all(&staged).unwrap();
        Box::pin(async move { Ok(staged) })
    }));
    let runs = ran.clone();
    state.db_restore_callback = Some(Arc::new(move |_, _| runs.lock().unwrap().push("restore")));
    let runs = ran.clone();
    state.db_backup_callback = Some(Arc::new(move |_, _| runs.lock().unwrap().push("backup")));
    let runs = ran.clone();
    state.db_query_callback = Some(Arc::new(move |_, op| {
        if !matches!(op, DbQueryOp::Status) {
            runs.lock().unwrap().push("query");
        }
        let up = !matches!(blocks, Blocks::OnceDeployed | Blocks::NeverAndNoWayBack);
        Box::pin(async move {
            if !up {
                return Err("asleep".to_string());
            }
            Ok(jkbase_control::api::DbQueryResult {
                status: 200,
                body: b"{}".to_vec(),
            })
        })
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.app".to_string());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    Harness {
        addr,
        token,
        store,
        ran,
        project_dir,
        _dir: dir,
    }
}

fn empty_targz() -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let tar = tar::Builder::new(gz);
    tar.into_inner().unwrap().finish().unwrap()
}

impl Harness {
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("http://{}/projects/app{path}", self.addr);
        reqwest::Client::new()
            .request(method, url)
            .bearer_auth(&self.token)
    }

    /// Every request that would start a VM of the project, or a build for one.
    fn starts(&self) -> Vec<(&'static str, reqwest::RequestBuilder)> {
        let post = |path: &'static str| (path, self.request(Method::POST, path));
        let with = |path, body: Value| (path, self.request(Method::POST, path).json(&body));
        let (deploy, build) = (post("/deploy"), post("/build"));
        vec![
            (deploy.0, deploy.1.body(empty_targz())),
            (build.0, build.1.body(empty_targz())),
            with("/rollback", json!({ "version": 1 })),
            post("/restart"),
            with("/db/schema", json!({ "sdl": "new" })),
            with("/db/restore", json!({ "backup_id": "whole" })),
            post("/db/backups"),
            with("/db/query", json!({ "query": "q" })),
        ]
    }

    fn live(&self) -> PathBuf {
        std::fs::read_link(self.project_dir.join("live")).unwrap()
    }

    fn on_v2(&self) {
        let project = self.store.get_project("app").unwrap().unwrap();
        assert_eq!(project.current_version, Some(2));
        assert_eq!(self.live(), self.version_dir("v2"));
        let versions = std::fs::read_dir(self.project_dir.join("deployments")).unwrap();
        assert_eq!(versions.count(), 2, "no tree is left behind");
    }

    fn version_dir(&self, v: &str) -> PathBuf {
        self.project_dir.join(Path::new("deployments")).join(v)
    }
}

async fn answer(r: reqwest::RequestBuilder) -> (u16, Value) {
    let r = r.send().await.unwrap();
    let status = r.status().as_u16();
    (status, r.json().await.unwrap_or_default())
}

#[tokio::test]
async fn nothing_that_starts_a_vm_goes_ahead() {
    let h = spawn(Blocks::Never).await;
    block(&h.store);
    for (path, request) in h.starts() {
        let (status, body) = answer(request).await;
        assert_eq!(status, 402, "{path}: {body}");
        let error = body["error"].as_str().unwrap();
        assert!(error.starts_with(TOLD), "{path}: {error}");
        assert!(
            error.ends_with("or until its limit is raised"),
            "{path}: {error}"
        );
    }
    assert_eq!(*h.ran.lock().unwrap(), Vec::<&str>::new());
    h.on_v2();
    assert!(h.store.list_builds("app").unwrap().is_empty());
    assert!(h.store.last_db_restore("app").unwrap().is_none());
    assert_eq!(h.store.list_db_backups("app").unwrap().len(), 1);
}

/// The new month has begun, and no metering tick has cleared the block yet.
#[tokio::test]
async fn last_months_block_refuses_nothing() {
    for path in 0..8 {
        let h = spawn(Blocks::Never).await;
        block(&h.store);
        let mut status = h.store.get_quota_status("app").unwrap().unwrap();
        status.blocked_month = month_start_epoch(status.blocked_month - 1);
        h.store.save_quota_status(&status).unwrap();
        let (path, request) = h.starts().remove(path);
        let (status, body) = answer(request).await;
        assert!((200..300).contains(&status), "{path}: {status} {body}");
    }
}

#[tokio::test]
async fn the_rest_of_the_api_answers_while_blocked() {
    let h = spawn(Blocks::Never).await;
    block(&h.store);
    for path in [
        "",
        "/status",
        "/logs",
        "/usage",
        "/quota",
        "/deployments",
        "/builds",
        "/db/backups",
    ] {
        let (status, body) = answer(h.request(Method::GET, path)).await;
        assert_eq!(status, 200, "{path}: {body}");
    }
    let secret = json!({ "key": "K", "value": "v" });
    let set = h.request(Method::POST, "/secrets").json(&secret);
    let unset = h.request(Method::DELETE, "/secrets/K");
    let quota = h.request(Method::POST, "/quota");
    let quota = quota.json(&json!({ "max_buckets": 1 }));
    for (what, request) in [
        ("set a secret", set),
        ("delete a secret", unset),
        ("another limit", quota),
        ("delete the project", h.request(Method::DELETE, "")),
    ] {
        let (status, body) = answer(request).await;
        assert!((200..300).contains(&status), "{what}: {status} {body}");
    }
    assert!(h.store.get_project("app").unwrap().is_none());
}

#[tokio::test]
async fn a_build_that_ends_while_blocked_leaves_the_old_version_live() {
    let h = spawn(Blocks::WhileBuilding).await;
    let build = h.request(Method::POST, "/build").body(empty_targz());
    assert_eq!(answer(build).await.0, 202);
    let ended = async {
        loop {
            let build = h.store.list_builds("app").unwrap().remove(0);
            if matches!(build.phase, BuildPhase::Succeeded | BuildPhase::Failed) {
                return build;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let build = tokio::time::timeout(Duration::from_secs(10), ended)
        .await
        .unwrap();
    assert_eq!(build.phase, BuildPhase::Failed);
    let error = build.error.unwrap();
    assert!(
        error.starts_with(&format!("activation failed: {TOLD}")),
        "{error}"
    );
    assert_eq!(*h.ran.lock().unwrap(), ["build"], "no VM was touched");
    h.on_v2();
}

/// The database sleeps before it can say what it makes of the schema: that isn't a rejection.
#[tokio::test]
async fn a_schema_that_could_not_be_checked_is_not_called_rejected() {
    let h = spawn(Blocks::OnceDeployed).await;
    let apply = h.request(Method::POST, "/db/schema");
    // The wait for the database, 40 s, passes at once.
    tokio::time::pause();
    let (status, body) = answer(apply.json(&json!({ "sdl": "new" }))).await;
    assert_eq!(status, 402, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(error.starts_with(TOLD), "{error}");
    assert!(error.contains("The new schema is live as v3"), "{error}");
    assert!(error.ends_with("roll back to v2"), "{error}");
    assert_eq!(h.live(), h.version_dir("v3"));
}

/// A schema the database did reject, and whose automatic rollback is refused.
#[tokio::test]
async fn a_refused_automatic_rollback_says_the_new_schema_is_live() {
    let h = spawn(Blocks::NeverAndNoWayBack).await;
    let apply = h.request(Method::POST, "/db/schema");
    tokio::time::pause();
    let (status, body) = answer(apply.json(&json!({ "sdl": "new" }))).await;
    assert_eq!(status, 422, "{body}");
    let error = body["error"].as_str().unwrap();
    assert!(
        error.contains("rolling back to v2 was refused (no way back)"),
        "{error}"
    );
    assert!(error.contains("the new schema is still live"), "{error}");
    assert_eq!(h.live(), h.version_dir("v3"));
}

#[tokio::test]
async fn a_raised_limit_unblocks_at_once() {
    let h = spawn(Blocks::Never).await;
    block(&h.store);
    let quota = |bytes: u64| {
        let r = h.request(Method::POST, "/quota");
        let r = r.header("x-admin-token", ADMIN);
        answer(r.json(&json!({ "bandwidth_bytes_per_month": bytes })))
    };
    // Raised, but not above what was used.
    let (status, body) = quota(99).await;
    assert_eq!(
        (status, &body["bandwidth_blocked"]),
        (200, &json!(true)),
        "{body}"
    );
    assert_eq!(
        answer(h.request(Method::POST, "/restart")).await.0,
        402,
        "still over"
    );
    let (status, body) = quota(100).await;
    assert_eq!(
        (status, &body["bandwidth_blocked"]),
        (200, &json!(false)),
        "{body}"
    );
    let (status, body) = answer(h.request(Method::POST, "/restart")).await;
    assert_eq!(status, 200, "{body}");
}

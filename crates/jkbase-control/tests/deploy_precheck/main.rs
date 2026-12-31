//! A deploy (or rollback) the server's `deploy_precheck_callback` refuses must leave the project
//! WHOLLY on its previous version. The refusal used to fire inside `deploy_callback`, after
//! `live` had already been swapped: the old VM kept running, but the next wake/restart/resume
//! booted the refused tree (for the [R4] tier-flip guard: an empty co-located DB beside the real
//! dedicated one). Covered here:
//!   1. the precheck sees the NEW deployment dir, not `live`;
//!   2. a refused deploy is a 409, `live` + `current_version` + history are untouched, the
//!      refused tree is removed, and the deploy callback (VM teardown/boot) never runs;
//!   3. a refused rollback likewise leaves `live` + `current_version` on the current version;
//!   4. an upload whose routing tables the strict parsers refuse is refused the same way
//!      ([`routing_tables`]);
//!   5. the committed slow set moves only at a deploy's commit point (`slow_set`);
//!   6. nor does the access map widen anywhere else, whatever fails (`access_map`).
//!   7. a data disk that the storage quota has no room for is refused (`volumes_size`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jkbase_common::config::AccessMap;
use jkbase_control::api::{AppState, DeployCommit, DeployRefused, HostFull, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store};

/// Marker a test tree carries to make the fake precheck refuse it.
const REFUSE: &str = "REFUSE";
/// Marker making the fake deploy callback REFUSE (bail before teardown) once the tree is live.
const CB_REFUSE: &str = "CB_REFUSE";
/// Marker making it refuse for a host without a free slot.
const CB_FULL: &str = "CB_FULL";
/// Marker making it refuse, and the slow set's writes fail from then on.
const CB_REFUSE_SLOW_FAULT: &str = "CB_REFUSE_SLOW_FAULT";
/// Marker making the fake deploy callback FAIL past teardown (a boot failure).
const CB_FAIL: &str = "CB_FAIL";

struct Harness {
    addr: std::net::SocketAddr,
    token: String,
    store: Store,
    deploy_dir: PathBuf,
    /// Dirs the precheck was called with, in order.
    prechecked: Arc<Mutex<Vec<PathBuf>>>,
    /// Versions the deploy callback was called with, in order.
    deployed: Arc<Mutex<Vec<u64>>>,
    /// The access map in force when the deploy callback last ran, before its commit point.
    access_uncommitted: Arc<Mutex<AccessMap>>,
}

async fn spawn(tag: &str) -> Harness {
    let mut base = std::env::temp_dir();
    base.push(format!("jkbase-precheck-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let store = Store::open(&base.join("db.redb")).unwrap();
    let logs = LogStore::new(base.join("logs"));
    let deploy_dir = base.join("data").join("hosting");
    std::fs::create_dir_all(&deploy_dir).unwrap();

    let tenant_id = "tenant-1".to_string();
    store
        .create_tenant(&auth::Tenant {
            id: tenant_id.clone(),
            email: "t@example.com".to_string(),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let raw_token = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: tenant_id.clone(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&raw_token).unwrap(),
            created_at: 1,
        })
        .unwrap();
    store
        .create_project(&Project {
            id: "app".to_string(),
            name: "app".to_string(),
            tenant_id: Some(tenant_id),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
        })
        .unwrap();

    let prechecked = Arc::new(Mutex::new(Vec::new()));
    let deployed = Arc::new(Mutex::new(Vec::new()));
    let mut state = AppState::new(store.clone(), logs, deploy_dir.clone());
    let pc = prechecked.clone();
    state.deploy_precheck_callback = Some(Box::new(move |_id: String, dir: PathBuf| {
        let pc = pc.clone();
        Box::pin(async move {
            let refuse = dir.join(REFUSE).exists();
            pc.lock().unwrap().push(dir);
            if refuse {
                anyhow::bail!("tier flip refused (test)");
            }
            Ok(())
        })
    }));
    let dc = deployed.clone();
    let access_uncommitted = Arc::new(Mutex::new(AccessMap::default()));
    let (seen, reads) = (access_uncommitted.clone(), store.clone());
    let live = deploy_dir.join("app").join("live");
    state.deploy_callback = Some(Box::new(
        move |_id: String, version: u64, commit: DeployCommit| {
            let dc = dc.clone();
            let live = live.clone();
            let store = reads.clone();
            *seen.lock().unwrap() = reads.project_access_map("app").unwrap();
            Box::pin(async move {
                // Like `handle_deploy`, the callback reads the tree through `live`.
                if live.join(CB_REFUSE).exists() {
                    return Err(DeployRefused("owner host changed (test)".to_string()).into());
                }
                if live.join(CB_REFUSE_SLOW_FAULT).exists() {
                    store.fail_slow_set_writes(true);
                    return Err(DeployRefused("owner host changed (test)".to_string()).into());
                }
                if live.join(CB_FULL).exists() {
                    return Err(HostFull("no room, try again (test)".to_string()).into());
                }
                // Past the last refusal: the commit point, then teardown + boot.
                commit.commit();
                dc.lock().unwrap().push(version);
                if live.join(CB_FAIL).exists() {
                    anyhow::bail!("VM failed to boot (test)");
                }
                Ok(())
            })
        },
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.app".to_string());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap();
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        reqwest::get(format!("http://{addr}/health")),
    )
    .await
    .expect("server did not come up")
    .expect("health request failed");

    Harness {
        addr,
        token: raw_token,
        store,
        deploy_dir,
        prechecked,
        deployed,
        access_uncommitted,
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

/// Like [`artifact`], plus symlink entries (name → link target).
fn artifact_with_links(files: &[(&str, &str)], links: &[(&str, &str)]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    for (name, body) in files {
        let mut h = tar::Header::new_gnu();
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, name, body.as_bytes()).unwrap();
    }
    for (name, target) in links {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        tar.append_link(&mut h, name, target).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

impl Harness {
    async fn deploy(&self, files: &[(&str, &str)]) -> reqwest::Response {
        self.deploy_raw(artifact(files)).await
    }

    async fn deploy_raw(&self, body: Vec<u8>) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("http://{}/projects/app/deploy", self.addr))
            .bearer_auth(&self.token)
            .body(body)
            .send()
            .await
            .unwrap()
    }

    async fn rollback(&self, version: u64) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("http://{}/projects/app/rollback", self.addr))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "version": version }))
            .send()
            .await
            .unwrap()
    }

    fn version_dir(&self, v: u64) -> PathBuf {
        self.deploy_dir
            .join("app")
            .join("deployments")
            .join(format!("v{v}"))
    }

    fn live_target(&self) -> PathBuf {
        std::fs::read_link(self.deploy_dir.join("app").join("live")).unwrap()
    }

    fn current_version(&self) -> Option<u64> {
        self.store
            .get_project("app")
            .unwrap()
            .unwrap()
            .current_version
    }

    fn history(&self) -> Vec<u64> {
        let mut v: Vec<u64> = self
            .store
            .list_deployments("app")
            .unwrap()
            .into_iter()
            .map(|d| d.version)
            .collect();
        v.sort();
        v
    }
}

impl Harness {
    /// The `deployments/v*` dirs on disk, sorted.
    fn version_dirs(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.deploy_dir.join("app").join("deployments"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
}

fn same(a: &Path, b: &Path) -> bool {
    a.canonicalize().unwrap() == b.canonicalize().unwrap()
}

mod access_map;
mod refusals;
mod routing_tables;
mod slow_set;
mod volumes_size;

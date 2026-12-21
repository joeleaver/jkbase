//! A kept Dockerfile layer cache must never cost the tenant a deploy (design §6.4). The build's
//! promotion-time quota gate runs before the deployment is fully staged, so it can keep a
//! capture that activation's storage cap then counts on top of the whole deployment. Activation
//! therefore drops the project's layer caches when the deploy fits only without them, records
//! why on the build, and deploys. Covered here, through the real build funnel and activation:
//!   1. cap 10, capture 6, artifact 5: the cache is dropped, the deploy goes live, the build
//!      record says why;
//!   2. a deploy that fits with its cache keeps it, with no note;
//!   3. a deploy too big even without the cache is refused, and the cache is kept.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use jkbase_control::api::{AppState, BuildContext, LayerCaches, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{
    BuildPhase, BuildRecord, DEFAULT_QUOTA, Project, ProjectState, QuotaLimits, Store,
};

const MIB: u64 = 1 << 20;
const CAP: u64 = 10 * MIB;
const CAPTURE: &str = "df-server-api-1.sealcap.img";

/// The server's layer caches, reduced to their files: every `df-*` in `buildcache/{id}/`.
struct FileLayerCaches {
    data_dir: PathBuf,
}

impl FileLayerCaches {
    fn files(&self, project_id: &str) -> Vec<PathBuf> {
        let dir = self.data_dir.join("buildcache").join(project_id);
        std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("df-"))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl LayerCaches for FileLayerCaches {
    fn footprint_bytes(&self, project_id: &str) -> u64 {
        use std::os::unix::fs::MetadataExt;
        self.files(project_id)
            .iter()
            .map(|p| std::fs::metadata(p).unwrap().blocks() * 512)
            .sum()
    }

    fn drop_all<'a>(
        &'a self,
        project_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = usize> + Send + 'a>> {
        Box::pin(async move {
            let files = self.files(project_id);
            for f in &files {
                std::fs::remove_file(f).unwrap();
            }
            files.len()
        })
    }

    fn drop_idle<'a>(
        &'a self,
        project_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = usize> + Send + 'a>> {
        self.drop_all(project_id)
    }
}

struct Harness {
    addr: std::net::SocketAddr,
    token: String,
    store: Store,
    capture: PathBuf,
}

/// A server whose build keeps a `capture_mib` layer cache and stages an `artifact_mib`
/// deployment, under a `CAP` storage quota.
async fn spawn(tag: &str, capture_mib: u64, artifact_mib: u64) -> Harness {
    let base = std::env::temp_dir().join(format!("jkbase-layercap-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let data = base.join("data");
    let deploy_dir = data.join("hosting");
    std::fs::create_dir_all(&deploy_dir).unwrap();

    let store = Store::open(&base.join("db.redb")).unwrap();
    let tenant_id = "tenant-1".to_string();
    store
        .create_tenant(&auth::Tenant {
            id: tenant_id.clone(),
            email: "t@example.com".to_string(),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    let token = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: tenant_id.clone(),
            name: "default".to_string(),
            token_hash: auth::hash_token(&token).unwrap(),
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
            offsite_backup: false,
        })
        .unwrap();
    store
        .set_quota(
            "app",
            &QuotaLimits {
                storage_bytes_max: CAP,
                ..DEFAULT_QUOTA
            },
        )
        .unwrap();

    let capture = data.join("buildcache").join("app").join(CAPTURE);
    let logs = LogStore::new(base.join("logs"));
    let mut state = AppState::new(store.clone(), logs, deploy_dir.clone());
    state.layer_caches = Some(Arc::new(FileLayerCaches {
        data_dir: data.clone(),
    }));
    let cap_path = capture.clone();
    state.build_callback = Some(Arc::new(move |ctx: BuildContext| {
        let (capture, deploy_dir) = (cap_path.clone(), deploy_dir.clone());
        Box::pin(async move {
            // What the orchestrator leaves: the promoted capture, and the staged deployment.
            write_mib(&capture, capture_mib);
            let staged = deploy_dir
                .join(&ctx.project_id)
                .join(format!(".staging-build-{}", ctx.build_id));
            write_mib(&staged.join("_servers").join("api.erofs"), artifact_mib);
            Ok(staged)
        })
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.app".to_string());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .unwrap()
    });
    Harness {
        addr,
        token,
        store,
        capture,
    }
}

/// `mib` MiB of real (allocated) data at `path`.
fn write_mib(path: &Path, mib: u64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![0x5a; (mib * MIB) as usize]).unwrap();
}

impl Harness {
    /// Run one build to a terminal record.
    async fn build(&self) -> BuildRecord {
        let resp = reqwest::Client::new()
            .post(format!("http://{}/projects/app/build", self.addr))
            .bearer_auth(&self.token)
            .body(b"source".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 202);
        let build_id = resp.json::<serde_json::Value>().await.unwrap()["build_id"]
            .as_u64()
            .unwrap();
        for _ in 0..500 {
            let rec = self.store.get_build("app", build_id).unwrap().unwrap();
            if matches!(rec.phase, BuildPhase::Succeeded | BuildPhase::Failed) {
                return rec;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("build {build_id} never finished");
    }
}

#[tokio::test]
async fn a_deploy_that_fits_only_without_its_layer_cache_drops_it_and_goes_live() {
    let h = spawn("drops", 6, 5).await;
    let rec = h.build().await;
    assert_eq!(rec.phase, BuildPhase::Succeeded, "{:?}", rec.error);
    assert_eq!(rec.deployed_version, Some(1));
    assert!(!h.capture.exists(), "the layer cache is dropped");
    assert_eq!(rec.notes.len(), 1, "{:?}", rec.notes);
    assert!(
        rec.notes[0].starts_with("layer cache not kept: storage quota"),
        "{}",
        rec.notes[0]
    );
}

#[tokio::test]
async fn a_deploy_that_fits_with_its_layer_cache_keeps_it() {
    let h = spawn("keeps", 6, 2).await;
    let rec = h.build().await;
    assert_eq!(rec.phase, BuildPhase::Succeeded, "{:?}", rec.error);
    assert!(h.capture.exists());
    assert!(rec.notes.is_empty(), "{:?}", rec.notes);
}

#[tokio::test]
async fn a_deploy_too_big_without_its_layer_cache_is_refused_and_keeps_it() {
    let h = spawn("refused", 6, 11).await;
    let rec = h.build().await;
    assert_eq!(rec.phase, BuildPhase::Failed);
    let error = rec.error.unwrap_or_default();
    assert!(error.contains("storage quota exceeded"), "{error}");
    assert!(h.capture.exists(), "dropping it would not have helped");
    assert!(rec.notes.is_empty(), "{:?}", rec.notes);
}

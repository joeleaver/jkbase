//! End-to-end check of the smart-HTTP git-push build trigger (build · D): a real
//! `git push` over the public `router()` must authenticate by per-project token,
//! land the objects in the per-project bare repo, and funnel the pushed tip into
//! the build pipeline as a gzipped source tar. Also covers token rejection.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use jkbase_control::api::{AppState, BuildCallback, BuildContext, router};
use jkbase_control::auth;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{
    BuildPhase, BuildRecord, Project, ProjectState, RepoTriggerConfig, Store,
};

/// Unique temp dir for one test run (no `Date::now`-free clock needed — pid +
/// the OS temp dir is enough isolation between concurrent test binaries).
fn scratch(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("jkbase-gitpush-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Run `git` in `dir` with a hermetic environment (no user/system gitconfig, no
/// credential prompt), returning the raw output.
fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir) // isolate from the developer's ~/.gitconfig
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("spawn git")
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = git(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn targz_entry_names(data: &[u8]) -> Vec<String> {
    let gz = flate2::read::GzDecoder::new(data);
    let mut ar = tar::Archive::new(gz);
    ar.entries()
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path().unwrap().to_string_lossy().to_string())
        .collect()
}

// Multi-thread: the test drives `git push` via a BLOCKING `Command::output()`,
// which would starve the in-process server task on a current-thread runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_push_authenticates_lands_and_triggers_build() {
    let base = scratch("e2e");
    let store = Store::open(&base.join("db.redb")).unwrap();
    let logs = LogStore::new(base.join("logs"));
    // data_dir = deploy_dir.parent(); bare repos live under {data_dir}/git/.
    let deploy_dir = base.join("data").join("hosting");
    std::fs::create_dir_all(&deploy_dir).unwrap();

    let project_id = "demo";
    store
        .create_project(&Project {
            id: project_id.to_string(),
            name: "demo".to_string(),
            tenant_id: Some("tenant-1".to_string()),
            current_version: None,
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();

    // Mint a per-project git-push token (store only its fingerprint).
    let token = auth::generate_git_token();
    store
        .save_repo_trigger(&RepoTriggerConfig {
            project_id: project_id.to_string(),
            tenant_id: Some("tenant-1".to_string()),
            git_token_fingerprint: Some(auth::token_fingerprint(&token)),
            git_token_created_at: 1,
        })
        .unwrap();

    // A build callback that captures the funnelled source tarball, then fails so
    // we don't drive the full deploy tail — we only assert the git→archive→funnel
    // hand-off delivered the right source.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let mut state = AppState::new(store, logs, deploy_dir);
    state.build_callback = Some(Arc::new(move |ctx: BuildContext| {
        let tx = tx.clone();
        Box::pin(async move {
            let _ = tx.send(ctx.source_tar_gz);
            anyhow::bail!("test stub: source captured")
        })
    }));
    let state = Arc::new(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone(), "jkbase.app".to_string());
    tokio::spawn(async move {
        axum::serve(listener, app.into_make_service())
            .await
            .expect("axum serve");
    });

    // Wait for the server to accept connections before pushing.
    tokio::time::timeout(
        Duration::from_secs(5),
        reqwest::get(format!("http://{addr}/health")),
    )
    .await
    .expect("server did not come up")
    .expect("health request failed");

    // Build a local repo with a jkbase.toml and push it.
    let work = base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git_ok(&work, &["init", "-q", "-b", "main"]);
    git_ok(&work, &["config", "user.email", "t@example.com"]);
    git_ok(&work, &["config", "user.name", "Tester"]);
    std::fs::write(work.join("jkbase.toml"), "[project]\nname = \"demo\"\n").unwrap();
    std::fs::write(work.join("index.html"), "<h1>hi</h1>").unwrap();
    git_ok(&work, &["add", "."]);
    git_ok(&work, &["commit", "-q", "-m", "init"]);

    // `timeout` guards against a server-side hang wedging CI.
    let good_url = format!("http://jkbase:{token}@{addr}/git/{project_id}");
    let push = Command::new("timeout")
        .args(["30", "git", "push", "-q", &good_url, "HEAD:main"])
        .current_dir(&work)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", &work)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("spawn git push");
    assert!(
        push.status.success(),
        "authenticated git push failed (status {:?}): {}",
        push.status.code(),
        String::from_utf8_lossy(&push.stderr)
    );

    // The objects landed in the per-project bare repo at refs/heads/main.
    let bare = base.join("data").join("git").join("demo.git");
    let tip = git(
        &work,
        &[
            "--git-dir",
            bare.to_str().unwrap(),
            "rev-parse",
            "refs/heads/main",
        ],
    );
    assert!(tip.status.success(), "bare repo has no refs/heads/main");

    // The push triggered a build whose source tar carries jkbase.toml.
    let source = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("build was not triggered within 15s")
        .expect("build callback channel closed");
    let names = targz_entry_names(&source);
    assert!(
        names.iter().any(|n| n.ends_with("jkbase.toml")),
        "funnelled source tar is missing jkbase.toml: {names:?}"
    );

    // A wrong token is rejected at info/refs (401), so the push fails.
    let bad_url = format!("http://jkbase:not-the-token@{addr}/git/{project_id}");
    let bad = git(&work, &["push", "-q", &bad_url, "HEAD:main"]);
    assert!(
        !bad.status.success(),
        "git push with a wrong token must be rejected"
    );
}

/// Cross-tenant takeover guard: a credential minted by tenant A must not push
/// into a project of the SAME slug that tenant B later (re)creates — even if the
/// credential record outlives the delete (auth re-checks the current owner).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_token_after_delete_recreate_is_rejected() {
    let base = scratch("takeover");
    let store = Store::open(&base.join("db.redb")).unwrap();
    let logs = LogStore::new(base.join("logs"));
    let deploy_dir = base.join("data").join("hosting");
    std::fs::create_dir_all(&deploy_dir).unwrap();
    let pid = "demo";

    // Tenant A creates the project and mints a token.
    let mk = |tenant: &str| Project {
        id: pid.to_string(),
        name: "demo".to_string(),
        tenant_id: Some(tenant.to_string()),
        current_version: None,
        state: ProjectState::Active,
        vm_ip: None,
        domains: vec![],
        generation: None,
        offsite_backup: false,
    };
    store.create_project(&mk("tenant-A")).unwrap();
    let token_a = auth::generate_git_token();
    store
        .save_repo_trigger(&RepoTriggerConfig {
            project_id: pid.to_string(),
            tenant_id: Some("tenant-A".to_string()),
            git_token_fingerprint: Some(auth::token_fingerprint(&token_a)),
            git_token_created_at: 1,
        })
        .unwrap();

    // Simulate a delete that recreated the same slug under tenant B but LEFT the
    // credential record behind (the auth tenant-check must reject it regardless).
    store.delete_project(pid).unwrap();
    store.create_project(&mk("tenant-B")).unwrap();

    let state = Arc::new(AppState::new(store, logs, deploy_dir));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state, "jkbase.app".to_string());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service()).await;
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        reqwest::get(format!("http://{addr}/health")),
    )
    .await
    .expect("server did not come up")
    .unwrap();

    let work = base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git_ok(&work, &["init", "-q", "-b", "main"]);
    git_ok(&work, &["config", "user.email", "a@example.com"]);
    git_ok(&work, &["config", "user.name", "A"]);
    std::fs::write(work.join("jkbase.toml"), "[project]\nname = \"demo\"\n").unwrap();
    git_ok(&work, &["add", "."]);
    git_ok(&work, &["commit", "-q", "-m", "x"]);

    let url = format!("http://jkbase:{token_a}@{addr}/git/{pid}");
    let push = Command::new("timeout")
        .args(["20", "git", "push", "-q", &url, "HEAD:main"])
        .current_dir(&work)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", &work)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("spawn git push");
    assert!(
        !push.status.success(),
        "tenant-A's stale token must NOT push into tenant-B's recreated project"
    );
}

/// Project `demo` with a commit ready to push, and 100 bytes used this month.
struct Pushing {
    store: Store,
    work: PathBuf,
    url: String,
    token: String,
    addr: std::net::SocketAddr,
    bare: PathBuf,
}

impl Pushing {
    async fn new(tag: &str, build: BuildCallback) -> Self {
        let base = scratch(tag);
        let store = Store::open(&base.join("db.redb")).unwrap();
        let deploy_dir = base.join("data").join("hosting");
        std::fs::create_dir_all(&deploy_dir).unwrap();
        store
            .create_project(&Project {
                id: "demo".to_string(),
                name: "demo".to_string(),
                tenant_id: Some("tenant-1".to_string()),
                current_version: None,
                state: ProjectState::Active,
                vm_ip: None,
                domains: vec![],
                generation: None,
                offsite_backup: false,
            })
            .unwrap();
        let token = auth::generate_git_token();
        store
            .save_repo_trigger(&RepoTriggerConfig {
                project_id: "demo".to_string(),
                tenant_id: Some("tenant-1".to_string()),
                git_token_fingerprint: Some(auth::token_fingerprint(&token)),
                git_token_created_at: 1,
            })
            .unwrap();
        let now = auth::timestamp();
        store
            .add_usage("demo", now / 3600 * 3600, 0, 100, 0, 0, 60)
            .unwrap();
        let mut state = AppState::new(store.clone(), LogStore::new(base.join("logs")), deploy_dir);
        state.build_callback = Some(build);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router(Arc::new(state), "jkbase.app".to_string());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service()).await;
        });

        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        git_ok(&work, &["init", "-q", "-b", "main"]);
        git_ok(&work, &["config", "user.email", "t@example.com"]);
        git_ok(&work, &["config", "user.name", "Tester"]);
        std::fs::write(work.join("jkbase.toml"), "[project]\nname = \"demo\"\n").unwrap();
        git_ok(&work, &["add", "."]);
        git_ok(&work, &["commit", "-q", "-m", "init"]);
        let url = format!("http://jkbase:{token}@{addr}/git/demo");
        let bare = base.join("data").join("git").join("demo.git");
        Self {
            store,
            work,
            url,
            token,
            addr,
            bare,
        }
    }

    /// Set the bandwidth cap; whether the project is blocked now.
    fn cap(&self, bytes: u64) -> bool {
        let mut limits = self.store.get_quota("demo").unwrap();
        limits.bandwidth_bytes_per_month = bytes;
        self.store.set_quota("demo", &limits).unwrap();
        let now = auth::timestamp();
        self.store.update_bandwidth_block("demo", now).unwrap()
    }
}

/// Over the bandwidth cap: git shows its user why, the branch stays where it was, and so the same
/// commit deploys once the project may start again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_over_the_bandwidth_cap_is_refused_and_works_later() {
    let (tx, mut built) = tokio::sync::mpsc::unbounded_channel::<()>();
    let p = Pushing::new(
        "bandwidth",
        Arc::new(move |_: BuildContext| {
            tx.send(()).unwrap();
            Box::pin(async { anyhow::bail!("test stub") })
        }),
    )
    .await;
    assert!(p.cap(99));
    let (work, url, token, addr) = (&p.work, &p.url, &p.token, p.addr);
    let bare = p.bare.to_str().unwrap();
    let pushed = || {
        let tip = ["--git-dir", bare, "rev-parse", "-q", "--verify", "main"];
        git(work, &tip).status.success()
    };

    let refused = git(work, &["push", url, "HEAD:main"]);
    assert!(!refused.status.success());
    let told = String::from_utf8_lossy(&refused.stderr);
    println!("{told}");
    assert!(
        told.contains("remote: this project is over its monthly bandwidth limit"),
        "{told}"
    );
    assert!(!pushed());

    // Blocked since the handshake: an empty push, which would otherwise be a 200.
    let late = |body: &'static str| {
        reqwest::Client::new()
            .post(format!("http://{addr}/git/demo/git-receive-pack"))
            .basic_auth("jkbase", Some(token))
            .body(body)
            .send()
    };
    assert_eq!(late("0000").await.unwrap().status().as_u16(), 402);

    assert!(!p.cap(100));
    assert_eq!(late("0000").await.unwrap().status().as_u16(), 200);
    assert!(built.try_recv().is_err());
    git_ok(work, &["push", "-q", url, "HEAD:main"]);
    assert!(pushed());
    tokio::time::timeout(Duration::from_secs(15), built.recv())
        .await
        .expect("the same commit builds now")
        .unwrap();
}

/// Accepted, but its build had to wait and the block came first: the refusal is on record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_accepted_push_that_is_refused_its_build_leaves_a_failed_one() {
    let (tx, mut building) = tokio::sync::mpsc::unbounded_channel::<()>();
    let go = Arc::new(tokio::sync::Notify::new());
    let end = go.clone();
    let p = Pushing::new(
        "queued",
        Arc::new(move |_: BuildContext| {
            tx.send(()).unwrap();
            let end = end.clone();
            Box::pin(async move {
                end.notified().await;
                anyhow::bail!("test stub")
            })
        }),
    )
    .await;
    let wait = Duration::from_secs(15);
    git_ok(&p.work, &["push", "-q", &p.url, "HEAD:main"]);
    tokio::time::timeout(wait, building.recv()).await.unwrap();
    git_ok(&p.work, &["commit", "-q", "--allow-empty", "-m", "second"]);
    git_ok(&p.work, &["push", "-q", &p.url, "HEAD:main"]);
    let second = git(&p.work, &["rev-parse", "HEAD"]).stdout;
    let second = String::from_utf8(second).unwrap().trim().to_string();

    assert!(p.cap(99));
    go.notify_one();
    let refused = async {
        loop {
            let builds = p.store.list_builds("demo").unwrap();
            let of_second = |b: &BuildRecord| b.source_commit.as_ref() == Some(&second);
            if let Some(b) = builds.into_iter().find(of_second) {
                return b;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let build = tokio::time::timeout(wait, refused).await.unwrap();
    assert_eq!(build.phase, BuildPhase::Failed);
    let error = build.error.unwrap();
    assert!(
        error.starts_with("this project is over its monthly bandwidth limit"),
        "{error}"
    );
    assert!(error.contains("push a new commit"), "{error}");
    assert!(building.try_recv().is_err(), "the second is not built");
}

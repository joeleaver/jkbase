//! `GET /projects/{id}/backup` and its `/waiting` list through the real router. Every tenant is
//! hostile: another's project answers exactly like a missing one, nothing in an answer is
//! another owner's or an earlier incarnation's, and one tenant can't make the server work
//! without end by asking.

use std::sync::Arc;

use jkbase_backup::ItemKind;
use jkbase_common::backup::{
    BackupSummary, FilesWaiting, WAITING_PAGE_DEFAULT, WAITING_PAGE_MAX, WaitingFilesPage,
    WaitingWhy,
};
use jkbase_control::api::{
    AppState, HookFuture, ObjectStoreHooks, SlowUsage, TenantBucket, WaitingRefused, router,
};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{
    CopySchedule, DEFAULT_QUOTA, LedgerOwner, Project, ProjectState, Reserve, SentObject, Store,
};

const ADMIN: &str = "admin-secret-for-this-test";
const WAITING: FilesWaiting = FilesWaiting {
    files: 3,
    bytes: 900,
    since_unix: Some(7),
    why: Some(WaitingWhy::Queued),
    slow_pending_files: 1,
    slow_pending_bytes: 5,
};

/// Backups are on; `broken`'s figures can't be read. A page's `next` is the limit it was asked
/// with, after the cursor.
struct Hooks;

impl ObjectStoreHooks for Hooks {
    fn evict(&self, _: &str) {}
    fn release_root<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> HookFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn slow_usage<'a>(&'a self, _: &'a str) -> HookFuture<'a, Result<SlowUsage, String>> {
        Box::pin(async { Err("not asked".into()) })
    }
    fn backup_files<'a>(
        &'a self,
        id: &'a str,
    ) -> HookFuture<'a, Result<Option<FilesWaiting>, String>> {
        Box::pin(async move {
            match id {
                "broken" => Err("unreadable".into()),
                _ => Ok(Some(WAITING)),
            }
        })
    }
    fn backup_waiting<'a>(
        &'a self,
        id: &'a str,
        cursor: Option<&'a str>,
        limit: usize,
    ) -> HookFuture<'a, Result<WaitingFilesPage, WaitingRefused>> {
        Box::pin(async move {
            match (id, cursor) {
                ("broken", _) => Err(WaitingRefused::Failed("unreadable".into())),
                (_, Some("bad")) => Err(WaitingRefused::BadCursor),
                _ => Ok(WaitingFilesPage {
                    on: true,
                    files: vec![],
                    next: Some(format!("{}:{limit}", cursor.unwrap_or("start"))),
                }),
            }
        })
    }
}

fn tenant(store: &Store, id: &str) -> String {
    let tenant = auth::Tenant {
        id: id.into(),
        email: format!("{id}@example.com"),
        password_hash: None,
        created_at: 1,
    };
    store.create_tenant(&tenant).unwrap();
    let token = auth::generate_token();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: id.into(),
            name: "default".into(),
            token_hash: auth::hash_token(&token).unwrap(),
            created_at: 1,
        })
        .unwrap();
    token
}

fn project(store: &Store, id: &str, tenant: &str) {
    store
        .create_project(&Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some(tenant.into()),
            current_version: None,
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
}

struct World {
    addr: std::net::SocketAddr,
    owner: String,
    other: String,
    store: Store,
    _dir: tempfile::TempDir,
}

async fn serve(on: bool) -> World {
    rationed(on, 100).await
}

/// Each tenant may ask `ration` times.
async fn rationed(on: bool, ration: u32) -> World {
    let dir = tempfile::tempdir().unwrap();
    let deploy_dir = dir.path().join("data").join("hosting");
    std::fs::create_dir_all(&deploy_dir).unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    let (owner, other) = (tenant(&store, "t"), tenant(&store, "u"));
    for (id, tenant) in [
        ("app", "t"),
        ("sibling", "t"),
        ("broken", "t"),
        ("theirs", "u"),
    ] {
        project(&store, id, tenant);
    }
    let logs = LogStore::new(dir.path().join("logs"));
    let mut state = AppState::new(store.clone(), logs, deploy_dir);
    state.admin_token = Some(ADMIN.into());
    state.backup_limiter = TenantBucket::new(ration, 3_600);
    if on {
        state.objectstore = Some(Arc::new(Hooks));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.app".into());
    tokio::spawn(async move { axum::serve(listener, app.into_make_service()).await });
    World {
        addr,
        owner,
        other,
        store,
        _dir: dir,
    }
}

async fn get(
    w: &World,
    path: &str,
    token: Option<&str>,
    admin: Option<&str>,
) -> (u16, serde_json::Value) {
    let mut req = reqwest::Client::new().get(format!("http://{}/projects/{path}", w.addr));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(a) = admin {
        req = req.header("x-admin-token", a);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or_default())
}

async fn summary(w: &World, id: &str) -> BackupSummary {
    let (st, body) = get(w, &format!("{id}/backup"), Some(&w.owner), None).await;
    assert_eq!(st, 200, "{body}");
    serde_json::from_value(body).unwrap()
}

/// Only the owner and the operator read either; anyone else gets what a missing project gets.
#[tokio::test]
async fn only_the_owner_or_the_operator_reads_a_projects_backups() {
    let w = serve(true).await;
    for route in ["backup", "backup/waiting"] {
        let path = |id: &str| format!("{id}/{route}");
        assert_eq!(get(&w, &path("app"), Some(&w.owner), None).await.0, 200);
        let (theirs, body) = get(&w, &path("theirs"), Some(&w.owner), None).await;
        let (missing, none) = get(&w, &path("nobody"), Some(&w.owner), None).await;
        assert_eq!((theirs, missing), (404, 404), "{route}");
        let text = |b: &serde_json::Value, id: &str| b.to_string().replace(id, "X");
        assert_eq!(text(&body, "theirs"), text(&none, "nobody"), "{route}");
        let guess = get(&w, &path("app"), Some(&w.other), Some("guess")).await;
        assert_eq!(guess.0, 404);
        assert_eq!(get(&w, &path("app"), None, None).await.0, 401);
        let operator = get(&w, &path("app"), Some(&w.other), Some(ADMIN)).await;
        assert_eq!(operator.0, 200, "{}", operator.1);
    }
}

/// The limit and its use are the owner's, all its projects together and nobody else's. Once it
/// is reached that is why files wait, though no pass has said so since a restart.
#[tokio::test]
async fn the_limit_is_the_owners_alone() {
    let w = serve(true).await;
    let reserve = |tenant, bytes| {
        let owner = LedgerOwner::Tenant(tenant);
        let r = w.store.reserve_backup(owner, bytes, 1, auth::timestamp());
        assert_eq!(r.unwrap(), Reserve::Granted);
    };
    let mut quota = DEFAULT_QUOTA;
    quota.storage_bytes_max = 500;
    for id in ["app", "sibling", "broken"] {
        w.store.set_quota(id, &quota).unwrap();
    }
    reserve("u", 77_777);
    reserve("t", 1_500);
    let s = summary(&w, "app").await;
    let l = s.limit.unwrap();
    assert_eq!(
        (l.used_bytes, l.used_files, l.limit_bytes),
        (1_500, 1, 3_000)
    );
    assert_eq!((l.used_percent, l.full_since_unix), (50, None));
    assert_eq!((s.on, s.files), (true, Some(WAITING)));

    reserve("t", 1_500);
    let s = summary(&w, "sibling").await;
    assert_eq!(s.limit.unwrap().used_percent, 100);
    assert!(s.limit.unwrap().full_since_unix.is_some_and(|t| t > 0));
    assert_eq!(s.files.unwrap().why, Some(WaitingWhy::LimitReached));
}

/// Each item's last good copies, and none of an earlier incarnation, another's perhaps.
#[tokio::test]
async fn copies_are_the_incarnations_own_and_good() {
    let w = serve(true).await;
    let now = auth::timestamp();
    let copy = |name: &str, age: u64, schedule| {
        let generation = w.store.project_generation("app").unwrap().unwrap();
        let item = w
            .store
            .backup_item("app", &generation, ItemKind::Files, "files");
        let sent = SentObject {
            name: name.into(),
            version_id: "v".into(),
        };
        w.store
            .record_files_copy(&item.unwrap(), sent, now - age, 1, schedule, None)
            .unwrap();
    };
    assert!(summary(&w, "app").await.items.is_empty());
    copy("r/1", 9_000, CopySchedule::Nightly);
    copy("r/h", 5_000, CopySchedule::Hourly);
    copy("r/2", 1_000, CopySchedule::Nightly);
    w.store.record_copy_verdict("r/1", "v", true, now).unwrap();
    w.store.record_copy_verdict("r/2", "v", false, now).unwrap();
    let items = summary(&w, "app").await.items;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, "files");
    let nightly = items[0].nightly.unwrap();
    assert_eq!(
        (nightly.data_unix, nightly.checked_unix),
        (now - 9_000, Some(now))
    );
    let hourly = items[0].hourly.unwrap();
    assert_eq!((hourly.data_unix, hourly.checked_unix), (now - 5_000, None));
    assert!(items[0].newer_copy_bad);

    w.store.tombstone_project("app").unwrap().unwrap();
    assert!(w.store.clear_project_tombstone("app").unwrap());
    project(&w.store, "app", "t");
    assert!(summary(&w, "app").await.items.is_empty(), "the old one's");
}

/// Off is said, with no limit or files shown; figures that can't be read are not "none".
#[tokio::test]
async fn off_and_unreadable_are_told_apart() {
    let w = serve(true).await;
    let s = summary(&w, "broken").await;
    assert_eq!((s.on, s.files, s.limit.is_some()), (true, None, true));
    let st = get(&w, "broken/backup/waiting", Some(&w.owner), None)
        .await
        .0;
    assert_eq!(st, 500);

    let w = serve(false).await;
    let s = summary(&w, "app").await;
    assert_eq!((s.on, s.files, s.limit), (false, None, None));
    let (st, body) = get(&w, "app/backup/waiting", Some(&w.owner), None).await;
    assert_eq!((st, &body["on"]), (200, &false.into()));
}

/// A page is bounded whatever is asked for, and a made-up cursor is the caller's error.
#[tokio::test]
async fn pages_are_bounded() {
    let w = serve(true).await;
    let max = WAITING_PAGE_MAX;
    for (query, want) in [
        ("", format!("start:{WAITING_PAGE_DEFAULT}")),
        ("?limit=0", "start:1".into()),
        ("?limit=7&cursor=c", "c:7".into()),
        ("?limit=99999999", format!("start:{max}")),
    ] {
        let path = format!("app/backup/waiting{query}");
        let (st, body) = get(&w, &path, Some(&w.owner), None).await;
        assert_eq!((st, body["next"].as_str()), (200, Some(want.as_str())));
    }
    for query in ["cursor=bad", "limit=-1", "limit=x"] {
        let path = format!("app/backup/waiting?{query}");
        assert_eq!(get(&w, &path, Some(&w.owner), None).await.0, 400, "{query}");
    }
}

/// A tenant asking without end is refused, over all projects and both routes together, and
/// alone: neither another tenant nor the operator is.
#[tokio::test]
async fn a_tenants_requests_are_rationed() {
    let w = rationed(true, 3).await;
    for (path, want) in [
        ("app/backup", 200),
        ("sibling/backup/waiting", 200),
        ("nobody/backup", 404),
        ("app/backup", 429),
        ("app/backup/waiting", 429),
        ("nobody/backup", 429),
    ] {
        assert_eq!(get(&w, path, Some(&w.owner), None).await.0, want, "{path}");
    }
    assert_eq!(get(&w, "theirs/backup", Some(&w.other), None).await.0, 200);
    let operator = get(&w, "app/backup", Some(&w.owner), Some(ADMIN)).await;
    assert_eq!(operator.0, 200);
}

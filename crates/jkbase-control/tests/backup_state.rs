//! `GET /projects/{id}/backup` and its `/waiting` list through the real router. Every tenant is
//! hostile: another's project answers exactly like a missing one, nothing in an answer is
//! another owner's or an earlier incarnation's, and one tenant can't make the server work
//! without end by asking.

use std::sync::{Arc, Mutex};

use jkbase_backup::ItemKind;
use jkbase_common::backup::{
    BackupSummary, FilesWaiting, LATE_AFTER_SECS, LastCopy, WAITING_PAGE_DEFAULT, WAITING_PAGE_MAX,
    WaitingFilesPage, WaitingWhy,
};
use jkbase_common::mail_backup::MailBackupState;
use jkbase_control::api::{
    AppState, FilesBackup, HookFuture, ObjectStoreHooks, SlowUsage, TenantBucket, WaitingRefused,
    router,
};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::test_support::{BadRow, plant_item_row};
use jkbase_control::store::{
    CopySchedule, DEFAULT_QUOTA, LedgerOwner, PlaneStep, Project, ProjectState, SentObject, Store,
    VerdictOutcome,
};

const ADMIN: &str = "admin-secret-for-this-test";
const WAITING: FilesWaiting = FilesWaiting {
    copy: LastCopy::Behind,
    files: 3,
    bytes: 900,
    since_unix: Some(7),
    why: Some(WaitingWhy::Queued),
    unreadable_files: 1,
    slow_pending_files: 1,
    slow_pending_bytes: 5,
    slow_files: 2,
    slow_bytes: 6,
};

/// Backups are on; every project's files stand as set here, but `broken`'s can't be read. A
/// page's `next` is the limit it was asked with, after the cursor.
struct Hooks(Arc<Mutex<FilesBackup>>);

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
    ) -> HookFuture<'a, Result<Option<FilesBackup>, String>> {
        Box::pin(async move {
            match id {
                "broken" => Err("unreadable".into()),
                _ => Ok(Some(*self.0.lock().unwrap())),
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
        })
        .unwrap();
}

struct World {
    addr: std::net::SocketAddr,
    owner: String,
    other: String,
    store: Store,
    files: Arc<Mutex<FilesBackup>>,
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
    let files = Arc::new(Mutex::new(FilesBackup {
        files: WAITING,
        refused_bytes: None,
    }));
    if on {
        state.objectstore = Some(Arc::new(Hooks(files.clone())));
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
        files,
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

/// What `id` has off-host, and its last booking given back, as after a send.
fn named(w: &World, id: &str, bytes: u64) {
    let generation = w.store.project_generation(id).unwrap().unwrap();
    w.store.set_backup_named(id, &generation, bytes, 1).unwrap();
    let owner = LedgerOwner::Tenant(if id == "theirs" { "u" } else { "t" });
    w.store
        .release_backup(owner, 0, 0, auth::timestamp())
        .unwrap();
}

fn small_quota(w: &World) {
    let mut quota = DEFAULT_QUOTA;
    quota.storage_bytes_max = 500;
    for id in ["app", "sibling", "broken"] {
        w.store.set_quota(id, &quota).unwrap();
    }
}

/// The limit and its use are the owner's, all its projects together and nobody else's. Once it
/// is reached that is why files wait, though no pass has said so since a restart.
#[tokio::test]
async fn the_limit_is_the_owners_alone() {
    let w = serve(true).await;
    small_quota(&w);
    named(&w, "theirs", 77_777);
    named(&w, "app", 1_500);
    let s = summary(&w, "app").await;
    let l = s.limit.unwrap();
    assert_eq!(
        (l.used_bytes, l.used_files, l.limit_bytes),
        (1_500, 1, 3_000)
    );
    assert_eq!(
        (l.used_percent, l.full, l.full_since_unix),
        (50, false, None)
    );
    let missing = FilesWaiting {
        copy: LastCopy::Missing,
        ..WAITING
    };
    assert_eq!((s.on, s.files), (true, Some(missing)));

    named(&w, "app", 3_000);
    let s = summary(&w, "sibling").await;
    let l = s.limit.unwrap();
    assert_eq!((l.used_percent, l.full), (100, true));
    assert!(l.full_since_unix.is_some_and(|t| t > 0));
    assert_eq!(s.files.unwrap().why, Some(WaitingWhy::LimitReached));
}

/// "The limit holds it back" is of now: not just under it, nor once copies expired or the quota
/// went up, whatever the last pass or the level said; and yes for one too big for what is left.
#[tokio::test]
async fn the_limit_is_blamed_only_while_it_holds_a_file_back() {
    use WaitingWhy::{LimitReached, Queued, SendingFailing, Unreadable};
    let w = serve(true).await;
    small_quota(&w);
    let says = |why, refused_bytes| {
        *w.files.lock().unwrap() = FilesBackup {
            files: FilesWaiting { why, ..WAITING },
            refused_bytes,
        };
    };
    named(&w, "app", 3_000);
    for (used, said, refused, full, want) in [
        (3_000, Queued, None, true, LimitReached),
        (3_000, SendingFailing, None, true, SendingFailing),
        (3_000, Unreadable, None, true, Unreadable),
        // Level still full (sticky), and room for a file.
        (2_900, Queued, None, false, Queued),
        (2_900, LimitReached, Some(100), false, Queued),
        (2_900, LimitReached, Some(101), false, LimitReached),
        (10, LimitReached, Some(101), false, Queued),
    ] {
        named(&w, "app", used);
        says(Some(said), refused);
        let s = summary(&w, "app").await;
        let l = s.limit.unwrap();
        assert_eq!(
            (l.full, l.full_since_unix.is_some()),
            (full, full),
            "{used}"
        );
        assert_eq!(s.files.unwrap().why, Some(want), "{used} {refused:?}");
    }
    // Nothing waits: nothing is held back, full or not.
    named(&w, "app", 3_000);
    says(None, None);
    assert_eq!(summary(&w, "app").await.files.unwrap().why, None);
}

/// Record a copy of `app`'s files, sent now, of `age` seconds ago.
fn copy(w: &World, name: &str, age: u64, schedule: CopySchedule) {
    let generation = w.store.project_generation("app").unwrap().unwrap();
    let item = w
        .store
        .backup_item("app", &generation, ItemKind::Files, "files");
    let sent = SentObject {
        name: name.into(),
        version_id: "v".into(),
    };
    let taken = auth::timestamp() - age;
    w.store
        .record_files_copy(&item.unwrap(), sent, taken, 1, schedule, None)
        .unwrap();
}

/// Each item's last good copies, and none of an earlier incarnation, another's perhaps.
#[tokio::test]
async fn copies_are_the_incarnations_own_and_good() {
    let w = serve(true).await;
    let now = auth::timestamp();
    copy(&w, "r/1", 9_000, CopySchedule::Nightly);
    copy(&w, "r/h", 5_000, CopySchedule::Hourly);
    copy(&w, "r/2", 1_000, CopySchedule::Nightly);
    w.store.record_copy_verdict("r/1", "v", true, now).unwrap();
    w.store.record_copy_verdict("r/2", "v", false, now).unwrap();
    let items = summary(&w, "app").await.items;
    assert_eq!(items.len(), 1);
    assert_eq!((items[0].kind.as_str(), items[0].late), ("files", false));
    let nightly = items[0].nightly.unwrap();
    assert!(nightly.data_unix.abs_diff(now - 9_000) < 60);
    assert_eq!(nightly.checked_unix, Some(now));
    let hourly = items[0].hourly.unwrap();
    assert!(hourly.data_unix.abs_diff(now - 5_000) < 60);
    assert_eq!(hourly.checked_unix, None);
    assert!(items[0].newer_copy_bad);

    assert_eq!(items[0].out_of_time, None);
    let item = w.store.list_backup_items("app").unwrap()[0].0;
    w.store.note_copy_out_of_time(&item, 70_000).unwrap();
    let said = summary(&w, "app").await.items[0].out_of_time.unwrap();
    assert_eq!((said.copies, said.files), (1, 70_000));

    w.store.tombstone_project("app").unwrap().unwrap();
    assert!(w.store.clear_project_tombstone("app").unwrap());
    project(&w.store, "app", "t");
    let items = summary(&w, "app").await.items;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].nightly, None, "the old one's");
    assert_eq!((items[0].hourly, items[0].since_unix), (None, None));
}

/// Files sent are said to be in a copy only if the last good copy holds them all: not before
/// any copy, nor when the one that did was found bad.
#[tokio::test]
async fn the_last_copy_is_current_only_if_good() {
    let w = serve(true).await;
    let sent = |copy| {
        w.files.lock().unwrap().files = FilesWaiting {
            copy,
            ..FilesWaiting::default()
        };
    };
    let now = auth::timestamp();
    let last = async || {
        let f = summary(&w, "app").await.files.unwrap();
        (f.copy, f.all_backed_up())
    };
    sent(LastCopy::Current);
    assert_eq!(last().await, (LastCopy::Missing, false), "none on record");
    copy(&w, "r/1", 9_000, CopySchedule::Nightly);
    assert_eq!(last().await, (LastCopy::Current, true));
    copy(&w, "r/2", 5_000, CopySchedule::Nightly);
    let bad = |name| {
        let said = w.store.record_copy_verdict(name, "v", false, now).unwrap();
        assert_eq!(said, VerdictOutcome::Recorded);
    };
    bad("r/2");
    assert_eq!(last().await, (LastCopy::Behind, false), "r/1 is older");
    bad("r/1");
    assert_eq!(last().await, (LastCopy::Missing, false));
    copy(&w, "r/3", 1_000, CopySchedule::Hourly);
    assert_eq!(last().await, (LastCopy::Current, true));
    sent(LastCopy::Behind);
    assert_eq!(last().await, (LastCopy::Behind, false));
}

/// What the project has is listed before any copy was begun of it, and what is never copied is
/// said to be.
#[tokio::test]
async fn what_should_be_copied_is_listed_uncopied() {
    let w = serve(true).await;
    let kinds = async |id: &str| {
        let s = summary(&w, id).await;
        assert_eq!(s.not_covered, ["disk"], "mail always is");
        assert!(s.items.iter().all(|i| i.since_unix.is_none() && !i.late));
        s.items.into_iter().map(|i| i.kind).collect::<Vec<_>>()
    };
    assert_eq!(kinds("app").await, ["files"]);
    assert_eq!(kinds("broken").await, ["files"], "unreadable is not none");
    w.store.set_deployed_tier("app", "shared").unwrap();
    assert_eq!(kinds("app").await, ["database", "files"]);
    w.files.lock().unwrap().files.copy = LastCopy::NoStore;
    assert_eq!(kinds("app").await, ["database"]);
    assert!(kinds("sibling").await.is_empty());
    // A mail server's disk, before the copy job ever looked.
    let tenant = w.store.get_project("sibling").unwrap().unwrap().tenant_id;
    w.store.approve_mail("sibling", "", 1).unwrap();
    (w.store
        .enable_mailboxes("sibling", &tenant.unwrap(), 1 << 20, 1))
    .unwrap();
    assert!(kinds("sibling").await.is_empty(), "no disk yet");
    let plane = w.store.mailbox_plane("sibling").unwrap().unwrap();
    let plane = w.store.record_mail_vm(&plane).unwrap().plane;
    let on = w.store.step_mailbox_plane(&plane, PlaneStep::On);
    on.unwrap().unwrap();
    // Apart from the rest, which a command line from before it would call "good" once checked.
    assert!(kinds("sibling").await.is_empty());
    let mail = summary(&w, "sibling").await.mail.unwrap();
    assert_eq!(mail.state, MailBackupState::NoCopy);
    assert!(
        !mail.late,
        "the disk is new, though its mailboxes are from 1970"
    );

    // Begun, it is listed once.
    let db = w.store.db_incarnation("app").unwrap().unwrap();
    w.store
        .db_backup_item("app", &db.project_generation, &db.incarnation)
        .unwrap();
    let items = summary(&w, "app").await.items;
    assert_eq!(items.len(), 1);
    assert!(items[0].since_unix.is_some() && items[0].nightly.is_none());
    // Dropped, not at all.
    w.store.record_db_dropped("app").unwrap();
    assert!(summary(&w, "app").await.items.is_empty());
}

/// Late as the operator is told of it: two days without a finished nightly.
#[test]
fn late_is_two_days_without_a_nightly() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    tenant(&store, "t");
    project(&store, "app", "t");
    let generation = store.project_generation("app").unwrap().unwrap();
    let id = store
        .backup_item("app", &generation, ItemKind::Files, "files")
        .unwrap();
    let row = store.get_backup_item(&id).unwrap().unwrap();
    let due = row.created_unix;
    let late = |now| store.nightly_age(&id, &row, now).unwrap().late;
    assert!(!late(due) && !late(due + LATE_AFTER_SECS - 1));
    assert!(late(due + LATE_AFTER_SECS));
}

/// A bad row of one thing is said to be, and hides nothing else of the page.
#[tokio::test]
async fn a_bad_row_hides_nothing_else() {
    let w = serve(true).await;
    w.store.set_deployed_tier("app", "colocated").unwrap();
    let generation = w.store.project_generation("app").unwrap().unwrap();
    let price = jkbase_common::disk_backup::PRICING.micro_usd_per_gb_month;
    (w.store)
        .set_disk_backup("app", &generation, Some(price))
        .unwrap();
    let disk = w.store.disk_backup_item("app", &generation);
    let disk = disk.unwrap().unwrap();
    copy(&w, "r/1", 60, CopySchedule::Nightly);
    let kinds =
        |s: &BackupSummary| -> Vec<String> { s.items.iter().map(|i| i.kind.clone()).collect() };
    let whole = summary(&w, "app").await;
    assert_eq!(whole.unreadable, Vec::<String>::new());
    assert_eq!(whole.items.len(), 3);
    for bad in BadRow::ALL {
        let mend = bad.plant(&w.store, &disk);
        let s = summary(&w, "app").await;
        assert_eq!(s.unreadable, ["disk"], "{bad:?}");
        let mut shown = kinds(&s);
        shown.sort_unstable();
        assert_eq!(shown, ["database", "files"], "{bad:?}");
        assert!(!s.not_covered.contains(&"disk".to_string()), "{bad:?}");
        assert_eq!(s.files, whole.files);
        assert!(summary(&w, "sibling").await.unreadable.is_empty());
        mend();
        assert_eq!(summary(&w, "app").await, whole, "{bad:?}");
    }

    // The files' own: whether they are copied isn't known, nor is it "never".
    let files = (w.store)
        .backup_item("app", &generation, ItemKind::Files, "files")
        .unwrap();
    for bad in [BadRow::Item, BadRow::Copy] {
        let mend = bad.plant(&w.store, &files);
        let s = summary(&w, "app").await;
        assert_eq!(s.unreadable, ["files"], "{bad:?}");
        assert!(!kinds(&s).contains(&"files".to_string()));
        assert_eq!(s.files.unwrap().copy, LastCopy::Unknown);
        mend();
    }

    // One that says nothing of itself, so it may be the disk's.
    plant_item_row(&w.store, &disk, b"{");
    let s = summary(&w, "app").await;
    assert_eq!(s.unreadable, ["disk", "unknown"]);
    assert!(kinds(&s).contains(&"files".to_string()));
}

/// Of a mail disk's rows the mailboxes' part says it.
#[tokio::test]
async fn a_bad_row_of_a_mail_disk_is_the_mailboxes() {
    let w = serve(true).await;
    w.store.approve_mail("app", "", 1).unwrap();
    w.store.enable_mailboxes("app", "t", 1 << 20, 1).unwrap();
    let plane = w.store.mailbox_plane("app").unwrap().unwrap();
    let plane = w.store.record_mail_vm(&plane).unwrap().plane;
    let on = w.store.step_mailbox_plane(&plane, PlaneStep::On);
    on.unwrap().unwrap();
    let item = w.store.mail_disk_item("app", &plane.mbx_id);
    let item = item.unwrap().unwrap();
    for bad in BadRow::ALL {
        let mend = bad.plant(&w.store, &item);
        let s = summary(&w, "app").await;
        assert_eq!(s.mail.unwrap().state, MailBackupState::Unreadable);
        assert_eq!(s.items.len(), 1, "{bad:?}");
        mend();
        let s = summary(&w, "app").await;
        assert_eq!(s.mail.unwrap().state, MailBackupState::NoCopy);
    }
}

/// A mailboxes' row that can't be read, a newer server's say, is said to be; the rest of the page stays.
#[tokio::test]
async fn unreadable_mailboxes_hide_nothing_else() {
    let w = serve(true).await;
    w.store.plant_plane_row("app", Some(b"{"));
    let s = summary(&w, "app").await;
    assert_eq!(s.mail.unwrap().state, MailBackupState::Unreadable);
    assert_eq!(s.items.len(), 1);
    assert!(s.files.is_some() && s.limit.is_some());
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
    assert!(s.items.is_empty());
    copy(&w, "r/1", 9_000, CopySchedule::Nightly);
    let s = summary(&w, "app").await;
    assert!(!s.on && s.items[0].nightly.is_some(), "an earlier copy");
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

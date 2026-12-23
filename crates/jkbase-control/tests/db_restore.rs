//! `/projects/{id}/db/restore`: the owner starts a restore and learns how it ended, and nobody
//! else learns anything.

use std::sync::{Arc, Mutex};

use jkbase_control::api::{AppState, router};
use jkbase_control::auth::{self, ApiToken};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{BackupStatus, DbRestore, FileFound, Project, ProjectState, Store};
use serde_json::{Value, json};

struct Harness {
    addr: std::net::SocketAddr,
    token: String,
    other_token: String,
    /// What the server was told to drive.
    begun: Arc<Mutex<Vec<DbRestore>>>,
    store: Store,
    _dir: tempfile::TempDir,
}

fn add_tenant(store: &Store, id: &str) -> String {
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

/// A control API with project `app` of `tenant-1`, holding the whole backup `whole` and the
/// unfinished one `part`.
async fn spawn(can_restore: bool) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    let token = add_tenant(&store, "tenant-1");
    let other_token = add_tenant(&store, "tenant-2");
    store
        .create_project(&Project {
            id: "app".to_string(),
            name: "app".to_string(),
            tenant_id: Some("tenant-1".to_string()),
            current_version: Some(1),
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    for id in ["whole", "part"] {
        store
            .create_db_backup("app", "tenant-1", id, &format!("app/{id}.tar"))
            .unwrap();
    }
    store
        .set_db_backup_status("app", "whole", BackupStatus::Complete, 1, "")
        .unwrap();

    let begun = Arc::new(Mutex::new(Vec::new()));
    let mut state = AppState::new(
        store.clone(),
        LogStore::new(dir.path().join("logs")),
        dir.path().join("data").join("hosting"),
    );
    if can_restore {
        let begun = begun.clone();
        state.db_restore_callback = Some(Arc::new(move |project, row| {
            assert_eq!(project, "app");
            begun.lock().unwrap().push(row);
        }));
    }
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
        other_token,
        begun,
        store,
        _dir: dir,
    }
}

impl Harness {
    fn url(&self) -> String {
        format!("http://{}/projects/app/db/restore", self.addr)
    }

    async fn start(&self, token: &str, backup: &str) -> (u16, Value) {
        let r = reqwest::Client::new()
            .post(self.url())
            .bearer_auth(token)
            .json(&json!({ "backup_id": backup }))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    }

    async fn last(&self, token: &str) -> (u16, Value) {
        let r = reqwest::Client::new()
            .get(self.url())
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    }
}

#[tokio::test]
async fn the_owner_learns_how_a_restore_ended() {
    let h = spawn(true).await;
    assert_eq!(h.last(&h.token).await, (200, Value::Null));

    let (code, started) = h.start(&h.token, "whole").await;
    assert_eq!(code, 202);
    // What CLIs before `restore_id` go by.
    assert_eq!(started["status"], "started");
    assert_eq!(started["backup_id"], "whole");
    // What the CLI waits by.
    assert!(started["limit_secs"].as_u64().unwrap() >= 2 * 60 * 60);
    let id = started["restore_id"].as_str().unwrap().to_string();
    assert_eq!(h.begun.lock().unwrap()[0].restore_id, id);

    let (_, running) = h.last(&h.token).await;
    assert_eq!(running["status"], "running");
    assert_eq!(running["restore_id"], id.as_str());
    let (code, busy) = h.start(&h.token, "whole").await;
    assert_eq!(code, 409);
    assert!(
        busy["error"]
            .as_str()
            .unwrap()
            .contains("already in progress")
    );
    assert_eq!(h.begun.lock().unwrap().len(), 1, "it was not driven");

    h.store
        .end_db_restore("app", &id, Err("disk full"))
        .unwrap();
    let (_, failed) = h.last(&h.token).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["reason"], "disk full");
    assert!(failed["ended_at_ms"].as_u64() >= failed["started_at_ms"].as_u64());
    let mut told: Vec<&str> = failed
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    told.sort_unstable();
    assert_eq!(
        told,
        [
            "backup_id",
            "ended_at_ms",
            "maybe_skipped",
            "reason",
            "restore_id",
            "started_at_ms",
            "status"
        ]
    );
    assert_eq!(
        h.start(&h.token, "whole").await.0,
        202,
        "and it can be tried again"
    );
}

#[tokio::test]
async fn nobody_else_starts_or_sees_one() {
    let h = spawn(true).await;
    h.start(&h.token, "whole").await;
    assert_eq!(h.last(&h.other_token).await.0, 404);
    assert_eq!(h.start(&h.other_token, "whole").await.0, 404);
    let anonymous = reqwest::get(h.url()).await.unwrap();
    assert_eq!(anonymous.status().as_u16(), 401);
    assert_eq!(h.begun.lock().unwrap().len(), 1);
}

/// Else it would show as running for ever, with nothing to end it.
#[tokio::test]
async fn a_restore_that_is_refused_is_not_on_record() {
    let h = spawn(true).await;
    assert_eq!(h.start(&h.token, "no-such").await.0, 404);
    assert_eq!(h.start(&h.token, "part").await.0, 409);
    assert_eq!(h.last(&h.token).await.1, Value::Null);

    let h = spawn(false).await;
    assert_eq!(h.start(&h.token, "whole").await.0, 503);
    assert_eq!(h.last(&h.token).await.1, Value::Null);
}

/// The list and a restore go by the same row. One without a checksum is said to be unchecked, and
/// restored all the same.
#[tokio::test]
async fn a_damaged_backup_is_listed_as_that_and_refused() {
    let h = spawn(true).await;
    let listed = async || {
        let r = reqwest::Client::new()
            .get(format!("http://{}/projects/app/db/backups", h.addr))
            .bearer_auth(&h.token)
            .send()
            .await
            .unwrap();
        let all: Vec<Value> = r.json().await.unwrap();
        let row = all.into_iter().find(|b| b["backup_id"] == "whole");
        let row = row.unwrap();
        (row["status"].clone(), row["unchecked"].clone())
    };
    assert_eq!(listed().await, (json!("complete"), json!(true)));
    h.store
        .complete_db_backup("app", "whole", 1, "aa", "")
        .unwrap();
    assert_eq!(listed().await, (json!("complete"), json!(false)));

    let row = h.store.get_db_backup("app", "whole").unwrap().unwrap();
    h.store
        .record_db_backup_check(&row, 1, FileFound::OtherBytes)
        .unwrap();
    assert_eq!(listed().await, (json!("damaged"), json!(false)));
    let (code, refused) = h.start(&h.token, "whole").await;
    assert_eq!(code, 409);
    let said = refused["error"].as_str().unwrap();
    assert!(said.contains("'whole' is damaged"), "{said}");
    assert_eq!(h.last(&h.token).await.1, Value::Null);
    assert!(h.begun.lock().unwrap().is_empty());

    h.store
        .record_db_backup_check(&row, 2, FileFound::Good)
        .unwrap();
    assert_eq!(h.start(&h.token, "whole").await.0, 202);
}

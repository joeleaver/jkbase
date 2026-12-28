//! `jkbase backup-status` against the control API's real router, whose route asks for a login as
//! well as the admin token.
#![cfg(unix)]

use std::sync::Arc;

use jkbase_control::api::{AppState, BackupBoard, router};
use jkbase_control::auth::{self, ApiToken, Tenant};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::Store;

const ADMIN: &str = "admin-token-of-this-test";
const LOGIN: &str = "login-token-of-this-test";

async fn serve(dir: &std::path::Path) -> String {
    let store = Store::open(&dir.join("db.redb")).unwrap();
    store
        .create_tenant(&Tenant {
            id: "t".into(),
            email: "t@example.com".into(),
            password_hash: None,
            created_at: 1,
        })
        .unwrap();
    store
        .save_api_token(&ApiToken {
            id: auth::generate_id(),
            tenant_id: "t".into(),
            name: "default".into(),
            token_hash: auth::hash_token(LOGIN).unwrap(),
            created_at: 1,
        })
        .unwrap();
    let mut state = AppState::new(store, LogStore::new(dir.join("logs")), dir.join("hosting"));
    state.admin_token = Some(ADMIN.into());
    state.backup_board = Some(Arc::new(BackupBoard::new(None)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state), "jkbase.test".into());
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{addr}")
}

/// Run the built CLI with `home` as its home, so no credentials of this machine's are read.
async fn backup_status(api: &str, home: &std::path::Path, login: Option<&str>) -> (bool, String) {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_jkbase"));
    cmd.args(["backup-status", "--json", "--api", api])
        .env("HOME", home)
        .env("JKBASE_ADMIN_TOKEN", ADMIN)
        .env("JKBASE_NO_UPDATE_CHECK", "1")
        .env_remove("JKBASE_TOKEN")
        .kill_on_drop(true);
    if let Some(t) = login {
        cmd.env("JKBASE_TOKEN", t);
    }
    let out = cmd.output().await.unwrap();
    let said = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8_lossy(&said).into())
}

#[tokio::test]
async fn sends_the_login_along_with_the_admin_token() {
    let dir = tempfile::tempdir().unwrap();
    let api = serve(dir.path()).await;

    let (ok, said) = backup_status(&api, dir.path(), Some(LOGIN)).await;
    assert!(ok && said.contains("\"alerts\""), "{said}");

    let (ok, said) = backup_status(&api, dir.path(), None).await;
    assert!(!ok && said.contains("not authenticated"), "{said}");
}

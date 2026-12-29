//! The first mailbox, all the way: from a host with none, by the control API and the mail edge's
//! own answer to what it can do, until a letter from outside is in its VM.

use super::*;
use jkbase_control::api::{AppState, router};
use jkbase_control::auth::{ApiToken, Tenant, hash_token};
use jkbase_control::logstore::LogStore;
use jkbase_mail::api::ApiState;
use jkbase_mail::policy::UdsPolicyClient;
use jkbase_mail::spool::Spool;

const TOKEN: &str = "jkb_shops";

/// What the edge that runs has on its loopback listener.
async fn edge_http(dir: &std::path::Path) -> String {
    let policy = Arc::new(UdsPolicyClient::new(dir.join("edge.sock")));
    let spool = Arc::new(Spool::open(dir.join("out")).await.unwrap());
    let state = ApiState::new(policy, spool, Arc::default());
    serve(jkbase_mail::api::router(Arc::new(state))).await
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await });
    addr
}

#[tokio::test]
async fn from_no_mailbox_to_a_letter_in_the_first() {
    let r = rig().await;
    let dir = r.dir.path().to_path_buf();
    let store = r.store.clone();
    let file = dir.join("needs");
    store.write_needs_file(&file).unwrap();
    let tenant = Tenant {
        id: "t1".into(),
        email: "t1@else.example".into(),
        password_hash: None,
        created_at: 1,
    };
    store.create_tenant(&tenant).unwrap();
    let token = ApiToken {
        id: "k1".into(),
        tenant_id: "t1".into(),
        name: "k".into(),
        token_hash: hash_token(TOKEN).unwrap(),
        created_at: 1,
    };
    store.save_api_token(&token).unwrap();

    let logs = LogStore::new(dir.join("logs"));
    let mut state = AppState::new(store.clone(), logs, dir.join("deploys"));
    state.mailboxes = crate::mail_vm::switched_on(&store, 640).unwrap();
    state.needs_file = Some(file.clone());
    state.admin_token = Some("adm".into());
    state.mail_edge_addr = Some(edge_http(&dir).await);
    let api = serve(router(Arc::new(state), "m.jkbase.test".into())).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let add = async |operator: bool| {
        let url = format!("http://{api}/projects/shop/mail/mailboxes");
        let mut req = http.post(url).bearer_auth(TOKEN);
        if operator {
            req = req.header("x-admin-token", "adm");
        }
        let body = r#"{"address":"jo@shop.example"}"#;
        let req = req.header("content-type", "application/json").body(body);
        req.send().await.unwrap().status().as_u16()
    };
    assert_eq!(add(false).await, 403);
    assert!(store.needs().unwrap().is_empty());
    assert_eq!(add(true).await, 200);
    let needs = std::fs::read_to_string(&file).unwrap();
    assert_eq!(needs, "jkbase-needs v1\nmailboxes server,edge\nend 1\n");

    // Its account in the VM. The other project's VM is looked at too.
    assert_eq!(r.round(&r.vms()).await, 2);
    let m = Mail {
        r,
        heard: Heard::default(),
    };
    let e = edge(&m, WELL).await;
    assert_eq!(e.receives("jo@shop.example").await.code, 250);
    e.dispatcher.settle().await;
    assert!(e.copies().await.is_empty());
    let letters = m.letters();
    assert_eq!(letters.len(), 1);
    assert!(letters[0].contains("RCPT TO:<jo@shop.example>"));
}

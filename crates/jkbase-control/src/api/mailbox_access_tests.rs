//! App passwords and setup links by the routes as they are served, over a stand-in for the mail
//! servers: whose they are, that a secret is in one answer only, and that a link gives one password.

use super::mail_outbound_tests::json;
use super::mailboxes_tests::{call, ready};
use super::*;
use crate::store::test_support::by;
use crate::store::{MailboxRefusal, NewAppPassword, PlaneStep};
use serde_json::{Value, json as j};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use tower::ServiceExt;

const PASSWORD: &str = "the-app-password";
const OF_JO: &str = "/projects/a/mail/mailboxes/jo@a.example/passwords";
const LINK: &str = "/projects/a/mail/mailboxes/jo@a.example/setup-link";

/// Mail servers that make a password when they are up.
pub(super) struct Servers {
    store: Store,
    down: AtomicBool,
    made: AtomicU32,
    pub(super) closed: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl MailAccess for Servers {
    async fn add_password(&self, what: PasswordRequest) -> Result<MadePassword, PasswordError> {
        tokio::task::yield_now().await;
        if self.down.load(Ordering::Relaxed) {
            return Err(PasswordError::Unavailable);
        }
        let tag = format!("pw-{}", self.made.fetch_add(1, Ordering::Relaxed));
        let new = NewAppPassword {
            mailbox_id: &what.mailbox_id,
            tag: &tag,
            name: &what.name,
        };
        let store = &self.store;
        let row = store.add_app_password(&what.project_id, by(&what.tenant_id), new, 1);
        let row = row.unwrap().map_err(PasswordError::Refused)?;
        Ok(MadePassword {
            tag,
            name: what.name,
            address: row.address,
            secret: PASSWORD.into(),
        })
    }

    fn close(&self, project_id: &str) {
        self.closed.lock().unwrap().push(project_id.into());
    }
}

/// The project's mail server has the mailbox.
fn made(st: &AppState) {
    let plane = st.store.mailbox_plane("a").unwrap().unwrap().mbx_id;
    let jo = st.store.list_mailboxes("a").unwrap().unwrap().remove(0);
    let done = st
        .store
        .mailbox_applied(&plane, &jo.id, jo.revision, "acc-jo");
    done.unwrap();
}

pub(super) async fn with_jo(tag: &str) -> (Arc<AppState>, Arc<Servers>) {
    let (st, servers) = with_jo_not_made(tag).await;
    made(&st);
    (st, servers)
}

pub(super) async fn with_jo_not_made(tag: &str) -> (Arc<AppState>, Arc<Servers>) {
    let st = ready(tag, true);
    call(&st, "t1", "POST", "/projects/a/mail/plane", j!({})).await;
    let new = j!({"address": "jo@a.example"});
    let (s, _) = call(&st, "t1", "POST", "/projects/a/mail/mailboxes", new).await;
    assert_eq!(s, StatusCode::OK);
    let seen = st.store.mailbox_plane("a").unwrap().unwrap();
    st.store.record_mail_vm(&seen).unwrap();
    let on = st.store.step_mailbox_plane(&seen, PlaneStep::On).unwrap();
    assert!(on.is_some());
    let servers = Arc::new(Servers {
        store: st.store.clone(),
        down: AtomicBool::new(false),
        made: AtomicU32::new(0),
        closed: Mutex::default(),
    });
    assert!(st.mail_access.set(servers.clone()).is_ok());
    (st, servers)
}

#[tokio::test]
async fn a_password_is_in_the_answer_that_made_it_and_nowhere_else() {
    let (st, servers) = with_jo("mbx-pw").await;
    let t1 = |m, p, b| call(&st, "t1", m, p, b);
    let (s, v) = t1("POST", OF_JO, j!({"name": "phone"})).await;
    assert_eq!((s, &v["password"]), (StatusCode::OK, &j!(PASSWORD)));
    assert_eq!(v["address"], "jo@a.example");
    let host = v["settings"]["imap"]["host"].as_str().unwrap();
    assert!(
        host.starts_with("mbx-") && host.contains(".mail."),
        "{host}"
    );
    let (_, listed) = t1("GET", OF_JO, j!({})).await;
    assert_eq!(
        (&listed[0]["name"], &listed[0]["state"]),
        (&j!("phone"), &j!("active"))
    );
    let (_, log) = t1("GET", "/projects/a/mail/changes", j!({})).await;
    let row = format!("{:?}", st.store.list_mailboxes("a").unwrap());
    for said in [listed.to_string(), log.to_string(), row] {
        assert!(!said.contains(PASSWORD), "{said}");
    }

    assert!(servers.closed.lock().unwrap().is_empty());
    let one = format!("{OF_JO}/pw-0");
    let (s, v) = t1("DELETE", &one, j!({})).await;
    assert_eq!((s, &v["pending"]), (StatusCode::OK, &j!(true)));
    assert_eq!(*servers.closed.lock().unwrap(), ["a"]);
    let (_, listed) = t1("GET", OF_JO, j!({})).await;
    assert_eq!(listed[0]["state"], "revoked");
    let (s, _) = t1("DELETE", &format!("{OF_JO}/pw-7"), j!({})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn suspending_and_deleting_end_the_sessions_too() {
    let (st, servers) = with_jo("mbx-cut").await;
    let jo = "/projects/a/mail/mailboxes/jo@a.example";
    call(&st, "t1", "PATCH", jo, j!({"suspended": true})).await;
    assert_eq!(servers.closed.lock().unwrap().len(), 1);
    call(&st, "t1", "DELETE", jo, j!({})).await;
    assert_eq!(servers.closed.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn they_are_the_owners_alone() {
    let (st, _) = with_jo("mbx-pw-own").await;
    call(&st, "t1", "POST", OF_JO, j!({"name": "phone"})).await;
    let one = format!("{OF_JO}/pw-0");
    for (m, p) in [
        ("GET", OF_JO),
        ("POST", OF_JO),
        ("DELETE", one.as_str()),
        ("POST", LINK),
        ("GET", LINK),
        ("DELETE", LINK),
        ("GET", "/projects/a/mail/client-settings"),
    ] {
        let (s, _) = call(&st, "t2", m, p, j!({"name": "x"})).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{m} {p}");
    }
    let (_, listed) = call(&st, "t1", "GET", OF_JO, j!({})).await;
    assert_eq!(
        (listed.as_array().unwrap().len(), &listed[0]["state"]),
        (1, &j!("active"))
    );
}

#[tokio::test]
async fn without_a_mail_server_or_the_switch_none_is_made() {
    let (st, servers) = with_jo("mbx-pw-off").await;
    servers.down.store(true, Ordering::Relaxed);
    let (s, _) = call(&st, "t1", "POST", OF_JO, j!({"name": "x"})).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);

    let off = ready("mbx-pw-off2", false);
    let app = super::mailbox_setup::routes().with_state(off.clone());
    let page = axum::http::Request::get("/mail/setup");
    let page = page.body(axum::body::Body::empty()).unwrap();
    assert_eq!(
        app.oneshot(page).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let (s, _) = take(
        &off,
        "192.0.2.1",
        &j!({"plane": "x", "mailbox": "y", "secret": "z"}),
    )
    .await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
}

async fn invite(st: &Arc<AppState>) -> Value {
    let (s, v) = call(st, "t1", "POST", LINK, j!({})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (page, link) = v["url"].as_str().unwrap().split_once('#').unwrap();
    assert!(
        page.starts_with("https://api.") && page.ends_with("/mail/setup"),
        "{page}"
    );
    let parts: Vec<&str> = link.split('.').collect();
    let [plane, mailbox, secret] = parts[..] else {
        panic!("{link}");
    };
    j!({"plane": plane, "mailbox": mailbox, "secret": secret})
}

async fn take(st: &Arc<AppState>, ip: &str, body: &Value) -> (StatusCode, Value) {
    let app = super::mailbox_setup::routes().with_state(st.clone());
    let req = axum::http::Request::post("/mail/setup")
        .header("content-type", "application/json")
        .header("x-real-ip", ip)
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    if response.status() == StatusCode::OK {
        assert_eq!(response.headers()["cache-control"], "no-store");
    }
    json(response).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_gives_one_password_however_many_click() {
    let (st, servers) = with_jo("mbx-link").await;
    let link = invite(&st).await;
    let clicks = (0..8).map(|_| {
        let (st, link) = (st.clone(), link.clone());
        tokio::spawn(async move { take(&st, "192.0.2.1", &link).await })
    });
    let mut got = Vec::new();
    for click in clicks.collect::<Vec<_>>() {
        got.push(click.await.unwrap());
    }
    got.sort_by_key(|(s, _)| *s);
    assert_eq!(
        (got[0].0, &got[0].1["password"]),
        (StatusCode::OK, &j!(PASSWORD))
    );
    assert!(got[1..].iter().all(|(s, _)| *s == StatusCode::NOT_FOUND));
    assert_eq!(servers.made.load(Ordering::Relaxed), 1);

    // Spent, wrong and expired sound the same.
    let mut wrong = link.clone();
    wrong["secret"] = "00".into();
    assert_eq!(take(&st, "192.0.2.2", &wrong).await, got[1]);
    let jo = st.store.list_mailboxes("a").unwrap().unwrap().remove(0);
    let long_ago = st
        .store
        .offer_mailbox_setup("a", by("t1"), &jo.address, "old", 1);
    long_ago.unwrap().unwrap();
    let mut old = link.clone();
    old["secret"] = "old".into();
    assert_eq!(take(&st, "192.0.2.2", &old).await, got[1]);
}

#[tokio::test]
async fn the_owner_sees_an_open_link_and_can_cancel_it() {
    let (st, servers) = with_jo("mbx-link-cancel").await;
    let t1 = |m| call(&st, "t1", m, LINK, j!({}));
    assert_eq!(t1("GET").await, (StatusCode::OK, Value::Null));
    assert_eq!(t1("DELETE").await.0, StatusCode::NOT_FOUND);
    let link = invite(&st).await;
    let (_, open) = t1("GET").await;
    let of = |key: &str| open[key].as_u64().unwrap();
    assert_eq!(
        of("expires_unix") - of("created_unix"),
        Store::SETUP_LINK_SECS
    );
    // The two times and nothing else: no secret, nor its hash.
    assert_eq!(open.as_object().unwrap().len(), 2);

    assert_eq!(t1("DELETE").await.0, StatusCode::OK);
    assert_eq!(t1("GET").await.1, Value::Null);
    assert_eq!(take(&st, "192.0.2.1", &link).await.0, StatusCode::NOT_FOUND);
    assert_eq!(servers.made.load(Ordering::Relaxed), 0);
    assert!(
        servers.closed.lock().unwrap().is_empty(),
        "nobody is cut off"
    );

    // One that was used isn't open, and can't be cancelled.
    let link = invite(&st).await;
    assert_eq!(take(&st, "192.0.2.1", &link).await.0, StatusCode::OK);
    assert_eq!(t1("GET").await.1, Value::Null);
    assert_eq!(t1("DELETE").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_link_used_before_its_mailbox_is_made_is_kept_for_later() {
    let (st, _) = with_jo_not_made("mbx-link-early").await;
    let link = invite(&st).await;
    let lines = || st.store.mailbox_changes("a", 1000).unwrap().len();
    let before = lines();
    let (s, _) = take(&st, "192.0.2.1", &link).await;
    assert_eq!((s, lines()), (StatusCode::SERVICE_UNAVAILABLE, before));
    made(&st);
    assert_eq!(take(&st, "192.0.2.1", &link).await.0, StatusCode::OK);
}

#[tokio::test]
async fn tries_are_limited_by_caller_and_links_by_project() {
    let (st, servers) = with_jo("mbx-link-often").await;
    let link = invite(&st).await;
    let mut wrong = link.clone();
    wrong["secret"] = "00".into();
    let mut last = StatusCode::OK;
    for _ in 0..21 {
        last = take(&st, "192.0.2.1", &wrong).await.0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    // Strangers use up nobody else's tries, nor the project's.
    servers.down.store(true, Ordering::Relaxed);
    for n in 0..10 {
        let (s, _) = take(&st, &format!("198.51.100.{n}"), &link).await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
    }
    servers.down.store(false, Ordering::Relaxed);
    let (s, _) = take(&st, "198.51.100.77", &link).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    // The link wasn't lost by it, and what is refused leaves no line in the owner's record.
    let lines = || st.store.mailbox_changes("a", 1000).unwrap().len();
    let before = lines();
    take(&st, "198.51.100.78", &link).await;
    assert_eq!(lines(), before);
    let row = st.store.list_mailboxes("a").unwrap().unwrap().remove(0);
    assert!(row.setup.is_some());
}

#[tokio::test]
async fn a_link_to_a_mailbox_with_all_its_passwords_is_not_spent() {
    let (st, servers) = with_jo("mbx-link-full").await;
    for n in 0..Store::MAX_APP_PASSWORDS {
        let (s, _) = call(&st, "t1", "POST", OF_JO, j!({"name": format!("p{n}")})).await;
        assert_eq!(s, StatusCode::OK);
    }
    let one = format!("{OF_JO}/pw-0");
    call(&st, "t1", "DELETE", &one, j!({})).await;
    let link = invite(&st).await;
    call(&st, "t1", "POST", OF_JO, j!({"name": "last"})).await;
    let made = servers.made.load(Ordering::Relaxed);
    let lines = || st.store.mailbox_changes("a", 1000).unwrap().len();
    let before = lines();
    for _ in 0..12 {
        let (s, _) = take(&st, "192.0.2.1", &link).await;
        assert_eq!(s, StatusCode::CONFLICT);
    }
    assert_eq!(
        (lines(), servers.made.load(Ordering::Relaxed)),
        (before, made)
    );
    // One goes, and the link works.
    call(&st, "t1", "DELETE", &format!("{OF_JO}/pw-1"), j!({})).await;
    assert_eq!(take(&st, "192.0.2.1", &link).await.0, StatusCode::OK);
}

#[tokio::test]
async fn an_address_is_found_however_it_is_written() {
    let (st, _) = with_jo("mbx-pw-case").await;
    let shouted = OF_JO.replace("jo@", "Jo@");
    let (one, link) = (format!("{shouted}/pw-0"), LINK.replace("jo@", "JO@"));
    for (m, p) in [
        ("POST", &*shouted),
        ("GET", &shouted),
        ("DELETE", &one),
        ("POST", &link),
        ("GET", &link),
        ("DELETE", &link),
    ] {
        let (s, _) = call(&st, "t1", m, p, j!({"name": "phone"})).await;
        assert_eq!(s, StatusCode::OK, "{m}");
    }
}

#[tokio::test]
async fn the_page_brings_everything_itself_and_tells_nobody() {
    let (st, _) = with_jo("mbx-page").await;
    for path in ["/mail/setup", "/mail/setup.js", "/mail/setup.css"] {
        let app = super::mailbox_setup::routes().with_state(st.clone());
        let req = axum::http::Request::get(path);
        let req = req.body(axum::body::Body::empty()).unwrap();
        let r = app.oneshot(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let h = r.headers();
        assert_eq!(h["cache-control"], "no-store");
        assert_eq!(h["referrer-policy"], "no-referrer");
        let policy = h["content-security-policy"].to_str().unwrap();
        assert!(policy.starts_with("default-src 'none'") && !policy.contains("unsafe"));
        let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        for out in ["http://", "https://", "//cdn", "innerHTML", "onclick"] {
            assert!(!body.contains(out), "{path}: {out}");
        }
    }
}

/// The offer the licence asks for, once there is an address.
#[tokio::test]
async fn the_page_names_the_source_of_the_mail_server() {
    let (st, _) = with_jo("mbx-source").await;
    let mut st = Arc::into_inner(st).unwrap();
    st.mail_source_page = Some("https://example.com/source.md".into());
    let app = super::mailbox_setup::routes().with_state(Arc::new(st));
    let req = axum::http::Request::get("/mail/setup");
    let req = req.body(axum::body::Body::empty()).unwrap();
    let r = app.oneshot(req).await.unwrap();
    let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    assert!(
        body.contains(r#"href="https://example.com/source.md""#),
        "{body}"
    );
}

#[tokio::test]
async fn a_refusal_names_the_rule() {
    let (st, _) = with_jo("mbx-pw-rule").await;
    let (s, _) = call(&st, "t1", "POST", OF_JO, j!({"name": "a\nb"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let jo = "/projects/a/mail/mailboxes/jo@a.example";
    call(&st, "t1", "PATCH", jo, j!({"suspended": true})).await;
    for path in [OF_JO, LINK] {
        let (s, _) = call(&st, "t1", "POST", path, j!({"name": "x"})).await;
        assert_eq!(s, StatusCode::CONFLICT, "{path}");
    }
    let refused = st
        .store
        .revoke_app_password("a", by("t1"), "jo@a.example", "pw-9", 1);
    assert_eq!(
        refused.unwrap().unwrap_err(),
        MailboxRefusal::NoSuchPassword
    );
}

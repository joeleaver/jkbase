//! The first mailbox of all: an operator's, with an edge that can, or none and no need either.

use super::mail_outbound_tests::{admin, json, state, tenant};
use super::*;
use crate::store::test_support::mail_sender;
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_common::needs::{PLATFORM_MAIL_DOMAIN, capabilities_text};
use serde_json::{Value, json as j};
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

const NONE: &str = "jkbase-needs v1\nend 0\n";
const NEEDED: &str = "jkbase-needs v1\nmailboxes server,edge\nend 1\n";

/// What the edge at the address says, and how often it was asked. Of several answers each is given
/// once, and the last from then on.
struct Edge {
    addr: String,
    asked: Arc<AtomicUsize>,
}

async fn edge(status: StatusCode, says: impl Into<String>) -> Edge {
    edge_in_turn(vec![(status, says.into())]).await
}

async fn edge_in_turn(says: Vec<(StatusCode, String)>) -> Edge {
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let page = get(move || {
        let nth = count.fetch_add(1, Ordering::SeqCst).min(says.len() - 1);
        let (status, text) = says[nth].clone();
        std::future::ready((status, [("location", "/moved")], text))
    });
    let moved = get(|| async { capabilities_text(&[MAILBOXES]) });
    let app = Router::new()
        .route(PATH_CAPABILITIES, page)
        .route("/moved", moved);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await });
    Edge { addr, asked }
}

async fn able() -> Edge {
    edge(StatusCode::OK, capabilities_text(&[MAILBOXES])).await
}

/// Two approved projects with mailboxes enabled and none made, as after a start, and memory for two
/// more.
struct Host {
    st: Arc<AppState>,
    dir: tempfile::TempDir,
}

fn host(tag: &str, edge: Option<&Edge>) -> Host {
    let mut st = Arc::into_inner(state(tag)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("needs");
    st.store.write_needs_file(&file).unwrap();
    st.mailboxes = true;
    st.needs_file = Some(file);
    st.mail_edge_addr = edge.map(|e| e.addr.clone());
    let room = 4 * MAIL_VM_SHARE_MIB as u64;
    st.mail_vm_budget_mib = room;
    for (p, t) in [("a", "t1"), ("b", "t2")] {
        mail_sender(&st.store, p, t, &format!("{p}.example"), false, 1);
        st.store.enable_mailboxes(p, t, room, 1).unwrap();
    }
    let st = Arc::new(st);
    Host { st, dir }
}

impl Host {
    async fn add(&self, who: &str, headers: HeaderMap, address: &str) -> (StatusCode, Value) {
        let project = if who == "t1" { "a" } else { "b" };
        let path = format!("/projects/{project}/mail/mailboxes");
        self.post(who, headers, &path, j!({ "address": address }))
            .await
    }

    async fn enable(&self, who: &str, headers: HeaderMap, project: &str) -> (StatusCode, Value) {
        let path = format!("/projects/{project}/mail/plane");
        self.post(who, headers, &path, j!({})).await
    }

    async fn post(
        &self,
        who: &str,
        headers: HeaderMap,
        path: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let app = mailboxes::routes()
            .layer(tenant(who))
            .with_state(self.st.clone());
        let mut req = axum::http::Request::post(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        req.headers_mut().extend(headers);
        json(app.oneshot(req).await.unwrap()).await
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("needs")).unwrap()
    }

    fn made(&self, project: &str) -> usize {
        let all = self.st.store.list_mailboxes(project).unwrap().unwrap();
        all.len()
    }

    fn untouched(&self, why: &str) {
        assert!(self.st.store.needs().unwrap().is_empty(), "{why}");
        assert_eq!(self.file(), NONE, "{why}");
        assert_eq!((self.made("a"), self.made("b")), (0, 0), "{why}");
    }
}

/// Approved, enabled, an edge that can: a customer's call still doesn't do what can't be undone.
#[tokio::test]
async fn the_first_is_an_operators_and_then_everybody_adds_their_own() {
    let e = able().await;
    let h = host("first-op", Some(&e));
    let mut wrong = HeaderMap::new();
    wrong.insert("x-admin-token", "guess".parse().unwrap());
    for headers in [HeaderMap::new(), wrong] {
        let (s, v) = h.add("t1", headers, "jo@a.example").await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert!(v["error"].as_str().unwrap().contains("operator"), "{v}");
        h.untouched("a customer's");
    }
    assert_eq!(e.asked.load(Ordering::SeqCst), 0, "not for a customer");

    let (s, _) = h.add("t1", admin(), "jo@a.example").await;
    assert_eq!(s, StatusCode::OK);
    assert!(h.st.store.has_need(&MAILBOXES).unwrap());
    assert_eq!((h.file().as_str(), h.made("a")), (NEEDED, 1));
    let since = h.st.store.needs().unwrap();

    // Again, and somebody else, with an edge that isn't asked any more.
    for (who, headers, to) in [
        ("t1", admin(), "jo@a.example"),
        ("t1", HeaderMap::new(), "jo@a.example"),
        ("t2", HeaderMap::new(), "bo@b.example"),
    ] {
        assert_eq!(h.add(who, headers, to).await.0, StatusCode::OK, "{to}");
    }
    assert_eq!((h.made("a"), h.made("b")), (1, 1));
    assert_eq!(h.st.store.needs().unwrap(), since);
    assert_eq!(
        e.asked.load(Ordering::SeqCst),
        2,
        "early, and before the write"
    );
}

/// So it is with switching them on, which takes memory and leaves a row.
#[tokio::test]
async fn until_the_first_only_an_operator_switches_mailboxes_on() {
    let e = able().await;
    let h = host("first-enable", Some(&e));
    for (p, t) in [("c", "t3"), ("d", "t4")] {
        mail_sender(&h.st.store, p, t, &format!("{p}.example"), false, 1);
    }
    let s = &h.st.store;
    let mut wrong = HeaderMap::new();
    wrong.insert("x-admin-token", "guess".parse().unwrap());
    let before = s.mail_vm_memory().unwrap();
    for headers in [HeaderMap::new(), wrong] {
        let (code, v) = h.enable("t3", headers, "c").await;
        assert_eq!(code, StatusCode::FORBIDDEN);
        assert!(v["error"].as_str().unwrap().contains("operator"), "{v}");
        assert_eq!(s.mailbox_plane("c").unwrap(), None);
        assert_eq!(s.mail_vm_memory().unwrap(), before);
    }
    // What is on already stays a repeat, whoever asks.
    let (code, _) = h.enable("t1", HeaderMap::new(), "a").await;
    assert_eq!(code, StatusCode::OK);
    // The operator's token opens no other owner's project, and needs the approval too.
    let (code, _) = h.enable("t4", admin(), "c").await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    s.revoke_mail("c", "", 1).unwrap();
    let (code, v) = h.enable("t3", admin(), "c").await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    assert!(v["error"].as_str().unwrap().contains("approval"), "{v}");
    s.approve_mail("c", "", 1).unwrap();
    assert_eq!(s.mailbox_plane("c").unwrap(), None);

    let (code, _) = h.enable("t3", admin(), "c").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(s.mailbox_changes("c", 1).unwrap()[0].who, "operator");
    h.untouched("switched on only");
    let (code, _) = h.enable("t4", HeaderMap::new(), "d").await;
    assert_eq!(code, StatusCode::FORBIDDEN, "still none made");

    assert_eq!(h.add("t1", admin(), "jo@a.example").await.0, StatusCode::OK);
    let (code, _) = h.enable("t4", HeaderMap::new(), "d").await;
    assert_eq!(code, StatusCode::OK, "from the first on, by itself");
    assert_eq!(s.mailbox_changes("d", 1).unwrap()[0].who, "t4");
}

#[tokio::test]
async fn an_edge_that_cannot_or_does_not_say_gets_no_mailbox_and_no_need() {
    let whole = capabilities_text(&[MAILBOXES]);
    let ok = StatusCode::OK;
    for (why, status, says) in [
        (
            "older than the question",
            StatusCode::NOT_FOUND,
            whole.clone(),
        ),
        (
            "another build",
            ok,
            capabilities_text(&[PLATFORM_MAIL_DOMAIN]),
        ),
        ("nothing", ok, capabilities_text(&[])),
        ("cut off", ok, whole.replace("end 1\n", "")),
        ("another page", ok, "<html>mailboxes</html>".into()),
        (
            "sent elsewhere",
            StatusCode::TEMPORARY_REDIRECT,
            String::new(),
        ),
        ("endless", ok, format!("{whole}{}", "x".repeat(1 << 20))),
    ] {
        let e = edge(status, says).await;
        let h = host("first-edge", Some(&e));
        let (s, v) = h.add("t1", admin(), "jo@a.example").await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{why}: {v}");
        assert!(v["error"].as_str().unwrap().contains("mail edge"), "{v}");
        let long = v["error"].as_str().unwrap().contains("too long");
        assert_eq!(long, why == "endless", "{v}");
        assert_eq!(e.asked.load(Ordering::SeqCst), 1, "{why}");
        h.untouched(why);
    }
    // Able when asked first, and another one by the time of the write.
    let old = (StatusCode::NOT_FOUND, String::new());
    let e = edge_in_turn(vec![(ok, whole), old]).await;
    let h = host("first-replaced", Some(&e));
    let (s, v) = h.add("t1", admin(), "jo@a.example").await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(e.asked.load(Ordering::SeqCst), 2);
    h.untouched("replaced meanwhile");

    // Nobody at the address, and no address.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    let asked = Arc::default();
    let gone = Edge { addr, asked };
    for e in [Some(&gone), None] {
        let h = host("first-gone", e);
        let (s, v) = h.add("t1", admin(), "jo@a.example").await;
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        h.untouched("nobody there");
    }
}

/// The need comes with a mailbox or not at all, and the list for the next start before both.
#[tokio::test]
async fn a_mailbox_that_is_refused_leaves_no_need() {
    let e = able().await;
    let mut h = host("first-refused", Some(&e));
    let (s, _) = h.add("t1", admin(), "jo@else.example").await;
    assert_ne!(s, StatusCode::OK);
    h.untouched("not its domain");
    // Not its project: as unknown to an operator's token as to anybody, and the edge not asked.
    let asked = e.asked.load(Ordering::SeqCst);
    let app = mailboxes::routes()
        .layer(tenant("t2"))
        .with_state(h.st.clone());
    let mut req = axum::http::Request::post("/projects/a/mail/mailboxes")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(r#"{"address":"jo@a.example"}"#))
        .unwrap();
    req.headers_mut().extend(admin());
    let s = app.oneshot(req).await.unwrap().status();
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(e.asked.load(Ordering::SeqCst), asked);

    // A list that can't be written, or that this server has no place for.
    let file = h.st.needs_file.clone().unwrap();
    for (place, want) in [
        (
            Some(h.dir.path().join("gone/needs")),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (None, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let mut st = Arc::into_inner(h.st).unwrap();
        st.needs_file = place;
        h.st = Arc::new(st);
        assert_eq!(h.add("t1", admin(), "jo@a.example").await.0, want);
        h.untouched("no list");
    }

    // The host stopped after the list and before the store had it: the next start puts that right,
    // so an older build may still start, and the mailbox can be asked for again.
    std::fs::write(&file, NEEDED).unwrap();
    h.st.store.write_needs_file(&file).unwrap();
    h.untouched("after the next start");
    let mut st = Arc::into_inner(h.st).unwrap();
    st.needs_file = Some(file);
    h.st = Arc::new(st);
    assert_eq!(h.add("t1", admin(), "jo@a.example").await.0, StatusCode::OK);
    assert_eq!((h.file().as_str(), h.made("a")), (NEEDED, 1));
}

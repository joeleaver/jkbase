//! An operator setting up the mail of a project that isn't its own, through the routes as they are
//! served: what it leaves is the owner's, and what is private to the owner stays shut.

use super::mail_outbound_tests::{json, tenant};
use super::mailboxes_tests::ready;
use super::*;
use crate::store::{DomainKind, DomainRecord, DomainStatus};
use axum::body::Body;
use serde_json::{Value, json as j};
use tower::ServiceExt;

const PLANE: &str = "/projects/a/mail/plane";
const DOMAINS: &str = "/projects/a/mail/domains";
const VERIFY: &str = "/projects/a/mail/domains/new.example/verify";
const OUTBOUND: &str = "/projects/a/mail/outbound";
const ALL: &str = "/projects/a/mail/mailboxes";
const JO: &str = "/projects/a/mail/mailboxes/jo@a.example";

/// The whole API over project `a` of t1, which also has the custom domain new.example with every
/// record in place; and logins of t1 and of t3, who owns nothing.
struct Api {
    st: Arc<AppState>,
    app: Router,
    logins: [(&'static str, String); 2],
}

impl Api {
    fn new(tag: &str) -> Self {
        let mut st = Arc::into_inner(ready(tag, true)).unwrap();
        let store = st.store.clone();
        st.dns_lookup = Arc::new(move |name, rtype| {
            let md = store.get_project_mail_domain("a", "new.example");
            let md = md.unwrap().unwrap();
            // The targets are tested where they are made: here every CNAME is as it should be.
            let guard = crate::mail::reconcile::MailSettings::new("m.jkbase.app", "ca-central-1");
            let guard = guard.unwrap().guard;
            let target = match name.split_once("._domainkey.") {
                Some((sel, _)) => {
                    let mut all = crate::mail::dkim::Selector::ALL.iter();
                    guard.dkim_name(*all.find(|s| s.to_string() == sel).unwrap(), &md.dom_id)
                }
                None => guard.bounce_name(&md.dom_id),
            };
            Box::pin(async move { Ok(if rtype == "CNAME" { vec![target] } else { vec![] }) })
        });
        let claimed = DomainRecord {
            host: "new.example".into(),
            project_id: "a".into(),
            tenant_id: "t1".into(),
            site: None,
            kind: DomainKind::Custom,
            status: DomainStatus::Active,
            token: String::new(),
            created_at: 0,
            acme_delegation: None,
        };
        assert!(st.store.claim_domain(&claimed).unwrap());
        let logins = ["t1", "t3"].map(|id| {
            let Extension(t) = tenant(id);
            st.store.create_tenant(&t).unwrap();
            let token = crate::auth::generate_token();
            let row = crate::auth::ApiToken {
                id: format!("login-{id}"),
                tenant_id: id.into(),
                name: "test".into(),
                token_hash: crate::auth::hash_token(&token).unwrap(),
                created_at: 0,
            };
            st.store.save_api_token(&row).unwrap();
            (id, token)
        });
        let st = Arc::new(st);
        let app = router(st.clone(), "jkbase.test".into());
        Self { st, app, logins }
    }

    async fn send(
        &self,
        who: &str,
        admin: Option<&str>,
        (method, path, body): (&str, &str, Value),
    ) -> (StatusCode, Value) {
        let token = &self.logins.iter().find(|(id, _)| *id == who).unwrap().1;
        let mut r = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json");
        if let Some(a) = admin {
            r = r.header("x-admin-token", a);
        }
        let r = r.body(Body::from(body.to_string())).unwrap();
        json(self.app.clone().oneshot(r).await.unwrap()).await
    }
}

fn setup() -> Vec<(&'static str, &'static str, Value)> {
    vec![
        ("POST", DOMAINS, j!({"domain": "new.example"})),
        ("GET", DOMAINS, j!({})),
        ("POST", VERIFY, j!({})),
        ("POST", OUTBOUND, j!({"note": "receipts"})),
        ("GET", OUTBOUND, j!({})),
        ("POST", PLANE, j!({})),
        ("GET", PLANE, j!({})),
        ("POST", ALL, j!({"address": "jo@a.example"})),
        ("GET", ALL, j!({})),
        ("PATCH", JO, j!({"quota_bytes": 512 << 20, "add_aliases": ["help@a.example"]})),
    ]
}

#[tokio::test]
async fn an_operator_sets_mail_up_as_the_owner_would() {
    let api = Api::new("op-setup");
    // Without the token, or with a wrong one: as a project that isn't there.
    for (method, path, body) in setup() {
        for admin in [None, Some("guess")] {
            let (s, v) = api.send("t3", admin, (method, path, body.clone())).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{method} {path}: {v}");
            let gone = path.replace("/a/", "/none/");
            let other = api.send("t3", admin, (method, &gone, body.clone())).await;
            assert_eq!(other.0, s);
            let said = |v: &Value| v["error"].as_str().unwrap().to_string();
            assert_eq!(said(&other.1), said(&v).replace("'a'", "'none'"));
        }
    }
    let st = &api.st.store;
    assert_eq!(st.list_mail_domains("a").unwrap().len(), 1);
    assert!(st.get_mail_outbound("a").unwrap().is_none());
    assert!(st.mailbox_plane("a").unwrap().is_none());

    for call in setup() {
        let at = format!("{} {}", call.0, call.1);
        let (s, v) = api.send("t3", Some("adm"), call).await;
        assert!(s.is_success(), "{at}: {s} {v}");
    }
    let domains = st.list_mail_domains("a").unwrap();
    assert_eq!(domains.len(), 2);
    assert!(domains.iter().all(|d| d.tenant_id == "t1" && d.verified_unix.is_some()));
    let outbound = st.get_mail_outbound("a").unwrap().unwrap();
    assert_eq!((outbound.tenant_id.as_str(), outbound.approved_unix), ("t1", None));
    assert_eq!(st.mailbox_plane("a").unwrap().unwrap().tenant_id, "t1");
    // The owner has it all, and sees whose doing it was.
    let (s, v) = api.send("t1", None, ("GET", ALL, j!({}))).await;
    assert_eq!((s, &v[0]["address"]), (StatusCode::OK, &j!("jo@a.example")));
    assert!(v[0]["aliases"].as_array().unwrap().contains(&j!("help@a.example")));
    let (_, log) = api.send("t1", None, ("GET", "/projects/a/mail/changes", j!({}))).await;
    let log = log.as_array().unwrap();
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(log.iter().all(|e| e["who"] == "operator"), "{log:?}");
    // The owner's own calls are the owner's.
    let quota = j!({"quota_bytes": 600 << 20});
    assert_eq!(api.send("t1", None, ("PATCH", JO, quota)).await.0, StatusCode::OK);
    assert_eq!(st.mailbox_changes("a", 1).unwrap()[0].who, "t1");
}

/// Mail still takes the project's approval.
#[tokio::test]
async fn an_operator_sets_nothing_up_without_mail_approval() {
    let api = Api::new("op-unapproved");
    api.st.store.revoke_mail("a", "", 2).unwrap();
    for call in [
        ("POST", DOMAINS, j!({"domain": "new.example"})),
        ("POST", PLANE, j!({})),
    ] {
        let (s, v) = api.send("t3", Some("adm"), call).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    }
}

#[tokio::test]
async fn what_is_the_owners_stays_shut_to_an_operator() {
    let api = Api::new("op-shut");
    for (method, path, body) in setup() {
        api.send("t1", None, (method, path, body)).await;
    }
    let before = api.st.store.list_mailboxes("a").unwrap();
    let shut = [
        ("GET", "mailboxes/jo@a.example/passwords", j!({})),
        ("POST", "mailboxes/jo@a.example/passwords", j!({"name": "phone"})),
        ("DELETE", "mailboxes/jo@a.example/passwords/x", j!({})),
        ("GET", "mailboxes/jo@a.example/setup-link", j!({})),
        ("POST", "mailboxes/jo@a.example/setup-link", j!({})),
        ("DELETE", "mailboxes/jo@a.example/setup-link", j!({})),
        ("GET", "mailboxes/jo@a.example/export", j!({})),
        ("POST", "mailboxes/jo@a.example/export", j!({"bucket": "b"})),
        ("GET", "held", j!({})),
        ("POST", "held/deliver", j!({"ids": []})),
        ("POST", "held/delete", j!({"ids": []})),
        ("GET", "keys", j!({})),
        ("POST", "keys", j!({"label": "k"})),
        ("DELETE", "keys/x", j!({})),
        ("GET", "log", j!({})),
        ("GET", "events", j!({})),
        ("DELETE", "mailboxes/jo@a.example", j!({})),
        ("POST", "mailboxes/jo@a.example/restore", j!({})),
        ("POST", "plane/disable", j!({})),
        ("DELETE", "plane", j!({"confirm": "a"})),
        ("DELETE", "domains/new.example", j!({})),
        ("POST", "domains/new.example/rotate", j!({})),
    ];
    for (method, path, body) in shut {
        let path = format!("/projects/a/mail/{path}");
        let (s, v) = api.send("t3", Some("adm"), (method, &path, body)).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{method} {path}: {v}");
        // Not for want of the thing itself.
        assert!(v["error"].as_str().unwrap().contains("'a' not found"), "{method} {path}: {v}");
    }
    let (s, _) = api.send("t3", Some("adm"), ("GET", "/projects/a/secrets", j!({}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    for suspended in [true, false] {
        let c = j!({"suspended": suspended, "quota_bytes": 700 << 20});
        let (s, v) = api.send("t3", Some("adm"), ("PATCH", JO, c)).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{v}");
    }
    assert_eq!(api.st.store.list_mailboxes("a").unwrap(), before);
    // The owner is let in, with the token or without.
    let mine = ("GET", "/projects/a/mail/keys", j!({}));
    assert_eq!(api.send("t1", Some("adm"), mine).await.0, StatusCode::OK);
    let c = j!({"suspended": true});
    assert_eq!(api.send("t1", Some("adm"), ("PATCH", JO, c)).await.0, StatusCode::OK);
}

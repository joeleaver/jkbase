//! Readable mail server names by the routes as they are served: who gets one, who keeps it, and
//! when programs are told it.

use super::mail_client_setup_tests::{all_three, with_jo};
use super::mailboxes_tests::call;
use super::*;
use crate::mail::dkim::{DkimKey, Selector};
use crate::store::test_support::mail_sender;
use crate::store::{MailDomainWrite, PlatformMailGrant};
use jkbase_common::mail_names::Points;
use serde_json::{Value, json as j};
use std::collections::HashMap;
use std::sync::Mutex;
use tower::ServiceExt;

const OURS: &str = "192.0.2.10";

struct World {
    st: Arc<AppState>,
    /// `a`'s random name.
    random: String,
    /// Name → its addresses. Missing: none. `fail`: the DNS server doesn't answer.
    dns: Arc<Mutex<HashMap<String, Vec<&'static str>>>>,
    /// Certificates asked for.
    asked: Arc<Mutex<Vec<String>>>,
}

/// `a` has mail and a DNS we can set; a certificate is there once it was asked for.
async fn world(tag: &str) -> World {
    let (st, random) = with_jo(tag).await;
    let mut st = Arc::into_inner(st).unwrap();
    let dns = Arc::new(Mutex::new(HashMap::from([(random.clone(), vec![OURS])])));
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let (zone, orders, certs) = (dns.clone(), asked.clone(), asked.clone());
    st.dns_lookup = Arc::new(move |name, kind| {
        let found = zone.lock().unwrap().get(&name).cloned().unwrap_or_default();
        Box::pin(async move {
            anyhow::ensure!(found != ["fail"], "no answer");
            let six = kind == "AAAA";
            let of_kind = found.iter().filter(|a| a.contains(':') == six);
            Ok(of_kind.map(|a| a.to_string()).collect())
        })
    });
    st.cert_request = Some(Arc::new(move |h| orders.lock().unwrap().push(h)));
    let kept = asked.clone();
    st.cert_remove = Some(Arc::new(move |h| kept.lock().unwrap().retain(|c| *c != h)));
    st.cert_status = Some(Arc::new(move |h| {
        match certs.lock().unwrap().iter().any(|c| c == h) {
            true => CertState::Issued,
            false => CertState::Missing,
        }
    }));
    World {
        st: Arc::new(st),
        random,
        dns,
        asked,
    }
}

impl World {
    fn at(&self, name: &str, to: &[&'static str]) {
        self.dns.lock().unwrap().insert(name.into(), to.to_vec());
    }

    async fn set(&self, tenant: &str, project: &str, name: &str) -> (StatusCode, Value) {
        let path = format!("/projects/{project}/mail/server-names");
        call(&self.st, tenant, "POST", &path, j!({ "name": name })).await
    }

    async fn told(&self, address: &str) -> String {
        let [thunderbird, ..] = all_three(&self.st, address).await;
        thunderbird.body
    }

    fn leads(&self, name: &str) -> Option<String> {
        let l = self.st.store.mailbox_server_name(name).unwrap();
        l.map(|l| l.plane.project_id)
    }

    fn gone(&self, domain: &str, project: &str) {
        let store = &self.st.store;
        store.remove_domain(domain).unwrap();
        store.remove_mail_domain(project, domain).unwrap();
    }

    /// The verified mail domain a.example passes from `a` to `b`, which has mail too.
    async fn moves_to_b(&self) {
        self.gone("a.example", "a");
        mail_sender(&self.st.store, "b", "t2", "a.example", false, 2);
        call(&self.st, "t2", "POST", "/projects/b/mail/plane", j!({})).await;
    }

    async fn remove(&self, name: &str) -> Value {
        let path = format!("/projects/a/mail/server-names/{name}");
        call(&self.st, "t1", "DELETE", &path, j!({})).await.1
    }
}

const MAIL: &str = "mail.a.example";

#[tokio::test]
async fn it_is_told_only_once_it_works_and_costs_no_order_before() {
    let w = world("sn-ready").await;
    let (s, n) = w.set("t1", "a", "Mail.A.example.").await;
    assert_eq!(
        (s, &n["state"]),
        (StatusCode::OK, &j!("dns_missing")),
        "{n}"
    );
    assert_eq!(n["record"]["name"], MAIL);
    assert_eq!(n["record"]["type"], "CNAME");
    assert_eq!(n["record"]["value"], w.random);

    // One address of two isn't ours; only IPv6; and no answer, which changes nothing.
    for (to, want) in [
        (&[OURS, "198.51.100.1"][..], "dns_elsewhere"),
        (&[OURS, "2001:db8::1"][..], "dns_elsewhere"),
        (&["fail"][..], "dns_elsewhere"),
        (&[][..], "dns_missing"),
    ] {
        w.at(MAIL, to);
        assert_eq!(w.set("t1", "a", MAIL).await.1["state"], want, "{to:?}");
        assert!(w.asked.lock().unwrap().is_empty());
        assert!(w.told("jo@a.example").await.contains(&w.random));
    }

    w.at(MAIL, &[OURS]);
    assert_eq!(w.set("t1", "a", MAIL).await.1["state"], "ready");
    assert_eq!(*w.asked.lock().unwrap(), [MAIL]);
    let told = w.told("jo@a.example").await;
    assert!(told.contains(MAIL) && !told.contains(&w.random), "{told}");

    // DNS goes elsewhere: the next look takes it back.
    w.at(MAIL, &["198.51.100.1"]);
    super::mailbox_server_names::refresh_server_names(&w.st).await;
    assert!(w.told("jo@a.example").await.contains(&w.random));
    assert_eq!(w.st.mail_names.points(MAIL), Points::Elsewhere);
}

#[tokio::test]
async fn only_on_a_verified_domain_of_ones_own() {
    let w = world("sn-who").await;
    // Another's project, another's domain, the domain itself, deeper, the platform's.
    let not_found = w.set("t2", "a", MAIL).await.0;
    assert_eq!(not_found, StatusCode::NOT_FOUND);
    for name in [
        "mail.b.example",
        "a.example",
        "x.mail.a.example",
        "*.a.example",
        "imap.jkbase.test",
        "smtp.jkbase.test",
    ] {
        let (s, _) = w.set("t1", "a", name).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(w.leads(name), None);
    }
    // One at a time.
    assert_eq!(w.set("t1", "a", MAIL).await.0, StatusCode::OK);
    let (s, _) = w.set("t1", "a", "imap.a.example").await;
    assert_eq!(s, StatusCode::CONFLICT);
    // `smtp.` comes with `imap.` on the platform's domain alone.
    w.remove(MAIL).await;
    assert_eq!(w.set("t1", "a", "imap.a.example").await.0, StatusCode::OK);
    assert_eq!(w.leads("imap.a.example").as_deref(), Some("a"));
    assert_eq!(w.leads("smtp.a.example"), None);
}

#[tokio::test]
async fn a_used_name_never_passes_to_the_domains_next_owner_by_itself() {
    let w = world("sn-moves").await;
    w.at(MAIL, &[OURS]);
    w.set("t1", "a", MAIL).await;
    assert_eq!(w.leads(MAIL).as_deref(), Some("a"));

    // Gone with the domain at once, and held against its next owner, who has other labels.
    w.moves_to_b().await;
    assert_eq!(w.leads(MAIL), None);
    let (s, e) = w.set("t2", "b", MAIL).await;
    assert_eq!(s, StatusCode::CONFLICT, "{e}");
    assert_eq!(w.leads(MAIL), None);
    assert_eq!(w.set("t2", "b", "post.a.example").await.0, StatusCode::OK);
    assert_eq!(w.leads("post.a.example").as_deref(), Some("b"));

    // Back at the first owner it works again.
    w.gone("a.example", "b");
    mail_sender(&w.st.store, "a", "t1", "a.example", false, 3);
    assert_eq!(w.leads(MAIL).as_deref(), Some("a"));

    // Removed is not given up; released is.
    assert_eq!(w.remove(MAIL).await["kept"], true);
    assert_eq!(w.leads(MAIL), None);
    w.moves_to_b().await;
    assert_eq!(w.set("t2", "b", MAIL).await.0, StatusCode::CONFLICT);
    assert_eq!(
        w.remove(&format!("{MAIL}?release=true")).await["kept"],
        false
    );
    call(
        &w.st,
        "t2",
        "DELETE",
        "/projects/b/mail/server-names/post.a.example",
        j!({}),
    )
    .await;
    assert_eq!(w.set("t2", "b", MAIL).await.0, StatusCode::OK);
    assert_eq!(w.leads(MAIL).as_deref(), Some("b"));
}

#[tokio::test]
async fn it_is_free_if_unused_or_when_the_mail_is_deleted() {
    let w = world("sn-free").await;
    // Never led here.
    w.set("t1", "a", MAIL).await;
    w.moves_to_b().await;
    assert_eq!(w.set("t2", "b", MAIL).await.0, StatusCode::OK);
    assert_eq!(w.leads(MAIL).as_deref(), Some("b"));

    // Used, and then the mail is deleted, with its passwords.
    let w = world("sn-free-2").await;
    w.at(MAIL, &[OURS]);
    w.set("t1", "a", MAIL).await;
    w.st.store.delete_mailbox_plane("a", 2).unwrap();
    assert_eq!(w.leads(MAIL), None);
    w.moves_to_b().await;
    assert_eq!(w.set("t2", "b", MAIL).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_verified_website_has_its_name_first() {
    let w = world("sn-web").await;
    let web = |project: &str, tenant: &str, status| DomainRecord {
        host: MAIL.into(),
        project_id: project.into(),
        tenant_id: tenant.into(),
        site: None,
        kind: DomainKind::Custom,
        status,
        token: "tok".into(),
        created_at: 0,
        acme_delegation: None,
    };
    w.at(MAIL, &[OURS]);
    w.set("t1", "a", MAIL).await;
    // A stranger claims the host, proves nothing, and lets it go: the certificate stays.
    let domains = Router::new()
        .route("/projects/{id}/domains", post(domains::add_domain))
        .route(
            "/projects/{id}/domains/{domain}",
            delete(domains::remove_domain),
        )
        .layer(super::mail_outbound_tests::tenant("t2"))
        .with_state(w.st.clone());
    let one = format!("/projects/b/domains/{MAIL}");
    for (method, path) in [("POST", "/projects/b/domains"), ("DELETE", one.as_str())] {
        let req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(j!({ "domain": MAIL }).to_string()));
        let done = domains.clone().oneshot(req.unwrap()).await.unwrap();
        assert!(done.status().is_success(), "{method}: {}", done.status());
        assert_eq!(*w.asked.lock().unwrap(), [MAIL], "{method}");
        assert_eq!(w.leads(MAIL).as_deref(), Some("a"));
    }
    // Such a claim shuts nothing while it stands, either.
    w.st.store
        .claim_domain(&web("b", "t2", DomainStatus::Pending))
        .unwrap();
    assert_eq!(w.leads(MAIL).as_deref(), Some("a"));
    w.st.store.remove_domain(MAIL).unwrap();
    w.st.store
        .claim_domain(&web("b", "t2", DomainStatus::Active))
        .unwrap();
    assert_eq!(w.leads(MAIL), None);
    let (_, all) = call(&w.st, "t1", "GET", "/projects/a/mail/server-names", j!({})).await;
    assert_eq!(all["names"][0]["state"], "website");
    assert_eq!(all["default"], w.random);
}

#[tokio::test]
async fn the_platforms_two_go_with_its_grant_alone() {
    let w = world("sn-platform").await;
    let store = &w.st.store;
    let needs = std::env::temp_dir().join(format!("jkbase-sn-{}", std::process::id()));
    let grant = |project: &str| {
        let g = store.grant_platform_mail_domain("jkbase.test", project, &needs, 1);
        let PlatformMailGrant::Granted(md) = g.unwrap() else {
            panic!("not granted")
        };
        let dkim = DkimKey {
            selector: Selector::Jk1,
            private_pkcs8_b64: "priv".into(),
            public_spki_b64: "pub".into(),
            created_unix: 1,
        };
        let done = store.verify_mail_domain(&md, dkim, 1).unwrap();
        assert_eq!(done, MailDomainWrite::Done);
    };
    grant("a");
    for name in ["mail.jkbase.test", "console.jkbase.test"] {
        assert_eq!(w.set("t1", "a", name).await.0, StatusCode::BAD_REQUEST);
    }
    w.at("imap.jkbase.test", &[OURS]);
    w.at("smtp.jkbase.test", &[OURS]);
    let (_, n) = w.set("t1", "a", "smtp.jkbase.test").await;
    assert_eq!(n["name"], "imap.jkbase.test");
    assert_eq!(n["smtp_name"], "smtp.jkbase.test");
    assert_eq!(n["state"], "ready");
    // The wildcard is there: no order.
    assert!(w.asked.lock().unwrap().is_empty());
    for name in ["imap.jkbase.test", "smtp.jkbase.test"] {
        assert_eq!(w.leads(name).as_deref(), Some("a"));
        assert!(w.st.mail_names.has(name));
    }
    assert!(w.told("jo@a.example").await.contains(&w.random));

    // Withdrawn: nobody's, and not the next holder's while the first has its mail.
    assert!(
        store
            .withdraw_platform_mail_domain("jkbase.test", "a", 2)
            .unwrap()
    );
    call(&w.st, "t2", "POST", "/projects/b/mail/plane", j!({})).await;
    grant("b");
    // Not a website's either, on HTTPS.
    super::mailbox_server_names::refresh_server_names(&w.st).await;
    assert!(w.st.mail_names.has("imap.jkbase.test") && w.st.mail_names.has("smtp.jkbase.test"));
    for name in ["imap.jkbase.test", "smtp.jkbase.test"] {
        assert_eq!(w.leads(name), None);
        assert_eq!(w.set("t2", "b", name).await.0, StatusCode::CONFLICT);
    }
}

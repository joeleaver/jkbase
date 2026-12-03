//! Adding a wildcard (TXT + per-domain ACME CNAME), input validation, the DNS-01
//! capability gate, and the verify → pending → active lifecycle.

use super::*;

#[tokio::test]
async fn add_returns_txt_and_a_random_per_domain_acme_cname() {
    let h = spawn("add", dns01()).await;
    let (st, a) = h.add(&h.t1, "app", "*.Play.DevelUp.win.").await;
    assert_eq!(st, 200, "{a}");
    assert_eq!(a["host"], "*.play.develup.win");
    assert_eq!(a["kind"], "wildcard");
    assert_eq!(a["status"], "pending");
    // Ownership is proven on the BASE, with the ordinary custom-domain TXT challenge.
    assert_eq!(
        a["verification"]["record"],
        "_jkbase-challenge.play.develup.win"
    );
    assert!(
        a["verification"]["value"]
            .as_str()
            .unwrap()
            .starts_with("jkb_")
    );
    assert_eq!(
        a["acme_challenge"]["record"],
        "_acme-challenge.play.develup.win"
    );
    let cname = a["acme_challenge"]["cname"].as_str().unwrap().to_string();
    let label = cname
        .strip_suffix("._acme-delegation.jkbase.app")
        .expect("CNAME target sits in the platform delegation zone");
    assert_eq!(label.len(), 32);

    // A second wildcard (any tenant) never shares the delegation target.
    let (st, b) = h.add(&h.t2, "rival", "*.other.example.com").await;
    assert_eq!(st, 200, "{b}");
    assert_ne!(b["acme_challenge"]["cname"].as_str().unwrap(), cname);

    // Pending: not routable, no cert requested.
    assert!(
        h.domain_map
            .read()
            .await
            .get("*.play.develup.win")
            .is_none()
    );
    assert!(h.cert_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_and_platform_wildcards_are_rejected() {
    let h = spawn("invalid", dns01()).await;
    for bad in [
        "*.jkbase.app",
        "*.api.jkbase.app",
        "*.db.jkbase.app",
        "*.co.uk",
        "*.com",
        "*.*.example.com",
        "a.*.example.com",
        "*.github.io",
        // Platform labels are LDH: the `_`-prefixed delegation zone is unclaimable.
        "_acme-delegation",
        "_acme-delegation.jkbase.app",
        "my_site",
    ] {
        let (st, v) = h.add(&h.t1, "app", bad).await;
        assert_eq!(st, 400, "{bad}: {v}");
    }
}

#[tokio::test]
async fn wildcards_are_refused_without_a_dns01_backend_but_route_on_plain_http() {
    let h = spawn("unsupported", WildcardSupport::Unsupported).await;
    let (st, v) = h.add(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(st, 501, "{v}");
    assert!(v["error"].as_str().unwrap().contains("DNS-01"), "{v}");
    assert!(h.store.get_domain("*.play.develup.win").unwrap().is_none());

    // Local dev (no TLS): no cert needed → no CNAME demanded; TXT alone activates it.
    let h = spawn("plain", WildcardSupport::PlainHttp).await;
    let (st, v) = h.add(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(st, 200, "{v}");
    assert!(v["acme_challenge"].is_null());
    let token = v["verification"]["value"].as_str().unwrap().to_string();
    h.publish(
        "_jkbase-challenge.play.develup.win",
        "TXT",
        &format!("\"{token}\""),
    );
    let (st, v) = h.verify(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["status"], "active");
    assert!(v["tls"].is_null());
    assert!(h.domain_map.read().await.contains_key("*.play.develup.win"));
}

#[tokio::test]
async fn verify_needs_txt_then_cname_and_stays_pending_until_the_cert_issues() {
    let h = spawn("verify", dns01()).await;
    let (_, a) = h.add(&h.t1, "app", "*.play.develup.win").await;
    let token = a["verification"]["value"].as_str().unwrap().to_string();
    let cname = a["acme_challenge"]["cname"].as_str().unwrap().to_string();

    // No TXT yet.
    let (st, v) = h.verify(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(st, 400, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("_jkbase-challenge.play.develup.win")
    );

    // TXT but no delegation CNAME: refused (issuance could never succeed).
    h.publish(
        "_jkbase-challenge.play.develup.win",
        "TXT",
        &format!("\"{token}\""),
    );
    let (st, v) = h.verify(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(st, 400, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("_acme-challenge.play.develup.win")
    );

    // A CNAME to some OTHER target (e.g. another domain's label) is not accepted.
    h.publish(
        "_acme-challenge.play.develup.win",
        "CNAME",
        "ffffffffffffffffffffffffffffffff._acme-delegation.jkbase.app.",
    );
    let (st, _) = h.verify(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(st, 400);

    h.publish(
        "_acme-challenge.play.develup.win",
        "CNAME",
        &format!("{cname}."),
    );
    let (st, v) = h.verify(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(st, 200, "{v}");
    // Verified (stored Active, routable, issuance requested) but reported Pending until
    // the cert exists.
    assert_eq!(v["status"], "pending");
    assert_eq!(v["tls"], "provisioning");
    assert!(v["verification"].is_null());
    let rec = h.store.get_domain("*.play.develup.win").unwrap().unwrap();
    assert_eq!(rec.status, DomainStatus::Active);
    let label = cname.split('.').next().unwrap();
    assert_eq!(
        h.domain_map.read().await["*.play.develup.win"]
            .acme_delegation
            .as_deref(),
        Some(label)
    );
    assert_eq!(
        *h.cert_requests.lock().unwrap(),
        vec!["*.play.develup.win".to_string()]
    );

    h.certs
        .lock()
        .unwrap()
        .insert("*.play.develup.win".into(), CertState::Issued);
    let (_, list) = h
        .call(&h.t1, reqwest::Method::GET, "/projects/app/domains", None)
        .await;
    let w = list
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["host"] == "*.play.develup.win")
        .unwrap();
    assert_eq!(w["status"], "active");
    assert_eq!(w["tls"], "active");
}

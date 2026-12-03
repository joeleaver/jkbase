//! Per-tenant caps and budgets (claims, ACME orders, verify rate), the cache's
//! exclusions, and retryable failures (given-up re-arm, DNS lookup errors).

use super::*;

#[tokio::test]
async fn wildcard_claims_are_capped_per_tenant() {
    let limits = WildcardLimits {
        max_pending_per_tenant: 2,
        max_per_tenant: 3,
        ..WildcardLimits::default()
    };
    let h = spawn_with("caps", WildcardSupport::PlainHttp, limits).await;
    for base in ["a.t1.com", "b.t1.com"] {
        let (st, v) = h.add(&h.t1, "app", &format!("*.{base}")).await;
        assert_eq!(st, 200, "{v}");
    }
    let (st, v) = h.add(&h.t1, "app", "*.c.t1.com").await;
    assert_eq!(st, 429, "{v}");
    // Verifying one frees a pending slot, up to the total cap.
    let (_, a) = h.add(&h.t1, "app", "*.a.t1.com").await; // already attached → 400
    assert!(a["error"].as_str().unwrap().contains("already attached"));
    let tok = h.store.get_domain("*.a.t1.com").unwrap().unwrap().token;
    h.publish("_jkbase-challenge.a.t1.com", "TXT", &tok);
    assert_eq!(h.verify(&h.t1, "app", "*.a.t1.com").await.0, 200);
    assert_eq!(h.add(&h.t1, "app", "*.c.t1.com").await.0, 200);
    let (st, v) = h.add(&h.t1, "app", "*.d.t1.com").await;
    assert_eq!(st, 429, "{v}");
    // Caps are per tenant.
    assert_eq!(h.add(&h.t2, "rival", "*.d.t1.com").await.0, 200);
}

/// Review: the old binary's boot grandfathering recreates cached hosts that have no
/// DOMAINS row as ACTIVE, proof-less custom domains. Wildcards (whose rows it can't
/// see) and pending hosts must therefore never be in the cache.
#[tokio::test]
async fn project_domain_cache_never_holds_wildcards_or_pending_hosts() {
    let h = spawn("cache", WildcardSupport::PlainHttp).await;
    let (st, a) = h.add(&h.t2, "rival", "*.victim.com").await;
    assert_eq!(st, 200);
    assert_eq!(h.add(&h.t2, "rival", "pending.example.com").await.0, 200);
    let cache = || h.store.get_project("rival").unwrap().unwrap().domains;
    assert!(cache().is_empty(), "{:?}", cache());

    // Even once verified, a wildcard stays out of it.
    let tok = a["verification"]["value"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.victim.com", "TXT", &tok);
    assert_eq!(h.verify(&h.t2, "rival", "*.victim.com").await.0, 200);
    assert!(cache().is_empty(), "{:?}", cache());
    // A verified exact host is cached as before.
    let tok = h
        .store
        .get_domain("pending.example.com")
        .unwrap()
        .unwrap()
        .token;
    h.publish("_jkbase-challenge.pending.example.com", "TXT", &tok);
    assert_eq!(h.verify(&h.t2, "rival", "pending.example.com").await.0, 200);
    assert_eq!(cache(), vec!["pending.example.com".to_string()]);
}

/// Review: after repeated failures the cert manager stops ordering and reports
/// `tls: failed`; re-verifying (DNS re-checked) re-arms issuance.
#[tokio::test]
async fn a_given_up_wildcard_reports_failed_and_reverify_rearms_it() {
    let h = spawn("failed", dns01()).await;
    let (_, a) = h.add(&h.t1, "app", "*.play.develup.win").await;
    let tok = a["verification"]["value"].as_str().unwrap().to_string();
    let cname = a["acme_challenge"]["cname"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.play.develup.win", "TXT", &tok);
    h.publish("_acme-challenge.play.develup.win", "CNAME", &cname);
    assert_eq!(h.verify(&h.t1, "app", "*.play.develup.win").await.0, 200);
    assert_eq!(h.cert_requests.lock().unwrap().len(), 1);

    h.certs.lock().unwrap().insert(
        "*.play.develup.win".into(),
        CertState::Failed { retry_at: None },
    );
    let w = h.list(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(w["tls"], "failed");
    assert_eq!(w["status"], "pending");

    // Re-verify with the CNAME gone: refused, nothing re-armed.
    h.dns
        .lock()
        .unwrap()
        .remove(&("_acme-challenge.play.develup.win".into(), "CNAME".into()));
    assert_eq!(h.verify(&h.t1, "app", "*.play.develup.win").await.0, 400);
    assert_eq!(h.cert_requests.lock().unwrap().len(), 1);
    // CNAME back: re-armed.
    h.publish("_acme-challenge.play.develup.win", "CNAME", &cname);
    assert_eq!(h.verify(&h.t1, "app", "*.play.develup.win").await.0, 200);
    assert_eq!(h.cert_requests.lock().unwrap().len(), 2);

    // A renewal that gave up while the old cert still serves stays `active`.
    h.certs.lock().unwrap().insert(
        "*.play.develup.win".into(),
        CertState::RenewalFailed { retry_at: None },
    );
    let w = h.list(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(w["tls"], "renewal-failed");
    assert_eq!(w["status"], "active");
}

/// Review a4: add → verify → remove over fresh bases fired an immediate, backoff-reset
/// order per verify. Every order is now charged to the TENANT's persisted budget (here
/// emulating the server's gate exactly: `charge_tenant_acme_order` per order attempt),
/// so churning names or removing them refunds nothing.
#[tokio::test]
async fn order_churn_via_readd_is_bounded_by_the_tenants_persisted_budget() {
    let h = spawn("churn", dns01()).await;
    let budget = AcmeOrderBudget {
        max_orders: 5,
        window_secs: 24 * 3600,
        ..AcmeOrderBudget::default()
    };
    for i in 0..12 {
        let host = format!("*.n{i}.attacker.com");
        let (st, a) = h.add(&h.t1, "app", &host).await;
        assert_eq!(st, 200, "{a}");
        let base = &host[2..];
        h.publish(
            &format!("_jkbase-challenge.{base}"),
            "TXT",
            a["verification"]["value"].as_str().unwrap(),
        );
        h.publish(
            &format!("_acme-challenge.{base}"),
            "CNAME",
            a["acme_challenge"]["cname"].as_str().unwrap(),
        );
        assert_eq!(h.verify(&h.t1, "app", &host).await.0, 200);
        assert_eq!(h.rm(&h.t1, "app", &host).await.0, 204);
    }
    // The API still asks for 12 certs; the cert manager's gate lets 5 orders through.
    let requested = h.cert_requests.lock().unwrap().clone();
    assert_eq!(requested.len(), 12);
    let allowed = requested
        .iter()
        .filter(|_| {
            h.store
                .charge_tenant_acme_order("tenant-1", 1_000, &budget)
                .unwrap()
                .is_none()
        })
        .count();
    assert_eq!(allowed, 5);
    // Another tenant has its own budget.
    assert!(
        h.store
            .charge_tenant_acme_order("tenant-2", 1_000, &budget)
            .unwrap()
            .is_none()
    );
}

/// Re-verify may re-arm a stopped cert only within the tenant's order budget; the
/// response says when it can retry.
#[tokio::test]
async fn rearm_is_refused_past_the_tenants_order_budget() {
    let h = spawn("rearm-budget", dns01()).await;
    let (_, a) = h.add(&h.t1, "app", "*.play.develup.win").await;
    let tok = a["verification"]["value"].as_str().unwrap().to_string();
    let cname = a["acme_challenge"]["cname"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.play.develup.win", "TXT", &tok);
    h.publish("_acme-challenge.play.develup.win", "CNAME", &cname);
    assert_eq!(h.verify(&h.t1, "app", "*.play.develup.win").await.0, 200);

    // Budget spent (default 20/day), cert manager reports the block.
    let now = jkbase_control::auth::timestamp();
    for _ in 0..AcmeOrderBudget::default().max_orders {
        h.store
            .charge_tenant_acme_order("tenant-1", now, &AcmeOrderBudget::default())
            .unwrap();
    }
    h.certs.lock().unwrap().insert(
        "*.play.develup.win".into(),
        CertState::Failed {
            retry_at: Some(now + 86_400),
        },
    );
    let w = h.list(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(w["tls"], "failed");
    assert!(w["tls_error"].as_str().unwrap().contains("budget"), "{w}");
    let before = h.cert_requests.lock().unwrap().len();
    let (st, v) = h.verify(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(st, 429, "{v}");
    assert!(
        v["error"].as_str().unwrap().contains("try again after"),
        "{v}"
    );
    assert_eq!(h.cert_requests.lock().unwrap().len(), before);
}

/// Review (TLS M2 root cause): a failed lookup is not "record missing". Verify answers a
/// retryable 503, and nothing about the claim changes.
#[tokio::test]
async fn a_failed_dns_lookup_is_a_retryable_503_not_a_verdict() {
    let h = spawn("dnsfail", WildcardSupport::PlainHttp).await;
    let (st, a) = h.add(&h.t1, "app", "*.dnsfail.example.com").await;
    assert_eq!(st, 200, "{a}");
    let token = a["verification"]["value"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.dnsfail.example.com", "TXT", &token);
    DNS_FAILING
        .lock()
        .unwrap()
        .push("_jkbase-challenge.dnsfail.example.com".into());
    let (st, v) = h.verify(&h.t1, "app", "*.dnsfail.example.com").await;
    assert_eq!(st, 503, "{v}");
    let row = h.store.get_domain("*.dnsfail.example.com").unwrap().unwrap();
    assert_eq!(row.status, DomainStatus::Pending);
    DNS_FAILING.lock().unwrap().clear();
    let (st, v) = h.verify(&h.t1, "app", "*.dnsfail.example.com").await;
    assert_eq!(st, 200, "{v}");
}

/// Review (API L2): verify spends outbound DNS on the tenant's schedule, so it is
/// bounded per tenant — and one tenant's burst doesn't limit another.
#[tokio::test]
async fn verify_is_rate_limited_per_tenant() {
    let h = spawn("verifyrate", WildcardSupport::PlainHttp).await;
    let (st, _) = h.add(&h.t1, "app", "*.vr.example.com").await;
    assert_eq!(st, 200);
    // The full burst always goes through (refill only adds)…
    for i in 0..20 {
        let (st, _) = h.verify(&h.t1, "app", "*.vr.example.com").await;
        assert_eq!(st, 400, "verify {i}: no TXT published yet");
    }
    // …then it's refused; refill is one per 6 s, so a quick run of 20 more must hit it.
    let mut limited = false;
    for _ in 0..20 {
        let (st, _) = h.verify(&h.t1, "app", "*.vr.example.com").await;
        limited |= st == 429;
    }
    assert!(limited, "never rate-limited");
    let (st, _) = h.verify(&h.t2, "rival", "*.vr.example.com").await;
    assert_ne!(st, 429, "another tenant's burst must not limit this one");
}

/// Review (API M1): a zero daily budget means "tenant certs disabled", not a panic in
/// the cert manager's reconcile loop.
#[test]
fn a_zero_order_budget_denies_instead_of_panicking() {
    let dir = std::env::temp_dir().join(format!("jkbase-zero-budget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("db.redb")).unwrap();
    let budget = AcmeOrderBudget {
        max_orders: 0,
        window_secs: 1000,
        ..AcmeOrderBudget::default()
    };
    assert_eq!(store.tenant_acme_retry_at("t1", 10, &budget).unwrap(), Some(1010));
    assert!(store.charge_tenant_acme_order("t1", 10, &budget).unwrap().is_some());
}

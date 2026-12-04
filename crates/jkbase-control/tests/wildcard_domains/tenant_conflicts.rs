//! Cross-tenant invariants: verified-overlap refusal, owner-only verify/remove, the
//! verify/remove race, and squats that must never beat the owner's proof.

use super::*;

#[tokio::test]
async fn a_base_verified_by_another_tenant_blocks_the_wildcard_and_vice_versa() {
    let h = spawn("conflict", dns01()).await;
    // Tenant-2 verified the exact base → tenant-1 can't take `*.base`.
    seed_active(&h, "sub.example.com", DomainKind::Custom);
    let (st, v) = h.add(&h.t1, "app", "*.sub.example.com").await;
    assert_eq!(st, 409, "{v}");

    // Tenant-2 verified a wildcard → tenant-1 can't take its exact base …
    seed_active(&h, "*.other.example.com", DomainKind::Wildcard);
    let (st, v) = h.add(&h.t1, "app", "other.example.com").await;
    assert_eq!(st, 409, "{v}");
    // … nor the same wildcard (global uniqueness, as for exact hosts).
    let (st, _) = h.add(&h.t1, "app", "*.other.example.com").await;
    assert_eq!(st, 409);
    // … but an exact host UNDER it is allowed (and wins routing once verified).
    let (st, v) = h.add(&h.t1, "app", "x.other.example.com").await;
    assert_eq!(st, 200, "{v}");

    // Verify-time re-check: a claim that was clean at add time loses if the other
    // tenant verified the overlapping base in the meantime.
    let (st, a) = h.add(&h.t1, "app", "*.late.example.com").await;
    assert_eq!(st, 200, "{a}");
    let token = a["verification"]["value"].as_str().unwrap().to_string();
    let cname = a["acme_challenge"]["cname"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.late.example.com", "TXT", &token);
    h.publish("_acme-challenge.late.example.com", "CNAME", &cname);
    seed_active(&h, "late.example.com", DomainKind::Custom);
    let (st, v) = h.verify(&h.t1, "app", "*.late.example.com").await;
    assert_eq!(st, 409, "{v}");
    assert_eq!(
        h.store
            .get_domain("*.late.example.com")
            .unwrap()
            .unwrap()
            .status,
        DomainStatus::Pending
    );
    assert!(!h.domain_map.read().await.contains_key("*.late.example.com"));
}

#[tokio::test]
async fn only_the_owner_can_verify_or_remove_and_removal_drops_route_and_cert() {
    let h = spawn("remove", WildcardSupport::PlainHttp).await;
    let (_, a) = h.add(&h.t1, "app", "*.play.develup.win").await;
    let token = a["verification"]["value"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.play.develup.win", "TXT", &token);

    // Another tenant can neither verify nor remove it (even via its own project path).
    let (st, _) = h.verify(&h.t2, "app", "*.play.develup.win").await;
    assert_eq!(st, 404);
    let (st, _) = h
        .call(
            &h.t2,
            reqwest::Method::DELETE,
            "/projects/rival/domains/*.play.develup.win",
            None,
        )
        .await;
    assert_eq!(st, 404);

    let (st, _) = h.verify(&h.t1, "app", "*.play.develup.win").await;
    assert_eq!(st, 200);
    assert!(h.domain_map.read().await.contains_key("*.play.develup.win"));

    let (st, _) = h
        .call(
            &h.t1,
            reqwest::Method::DELETE,
            "/projects/app/domains/%2A.play.develup.win",
            None,
        )
        .await;
    assert_eq!(st, 204);
    assert!(h.store.get_domain("*.play.develup.win").unwrap().is_none());
    assert!(!h.domain_map.read().await.contains_key("*.play.develup.win"));
    assert_eq!(
        *h.cert_removed.lock().unwrap(),
        vec!["*.play.develup.win".to_string()]
    );
}

/// Review F: verify reads the claim, awaits DNS, then writes. A removal during that
/// wait — and another tenant's fresh claim on the freed key — must survive: the
/// write re-reads the row in its txn and refuses a stale claim.
#[tokio::test]
async fn verify_racing_a_removal_neither_resurrects_nor_clobbers() {
    let h = spawn("race", WildcardSupport::PlainHttp).await;
    let (st, a) = h.add(&h.t1, "app", "*.race.example.com").await;
    assert_eq!(st, 200, "{a}");
    let token = a["verification"]["value"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.race.example.com", "TXT", &token);

    DNS_DELAY_MS.store(800, std::sync::atomic::Ordering::SeqCst);
    let (addr, t1) = (h.addr, h.t1.clone());
    let verify = tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!(
                "http://{addr}/projects/app/domains/*.race.example.com/verify"
            ))
            .bearer_auth(t1)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (st, _) = h.rm(&h.t1, "app", "*.race.example.com").await;
    assert_eq!(st, 204);
    let (st, v) = h.add(&h.t2, "rival", "*.race.example.com").await;
    assert_eq!(st, 200, "{v}");
    let verify_status = verify.await.unwrap();
    DNS_DELAY_MS.store(0, std::sync::atomic::Ordering::SeqCst);

    assert_eq!(verify_status, 409);
    let row = h.store.get_domain("*.race.example.com").unwrap().unwrap();
    assert_eq!(row.tenant_id, "tenant-2");
    assert_eq!(row.status, DomainStatus::Pending);
    assert!(!h.domain_map.read().await.contains_key("*.race.example.com"));
}

/// Review: an unverified claim must not lock the real owner out forever. A fresh
/// foreign claim holds (409); once stale it is replaced, and whoever proves DNS wins.
#[tokio::test]
async fn a_stale_pending_squat_is_taken_over_by_the_owner() {
    let fresh = spawn("squat-fresh", dns01()).await;
    let (st, _) = fresh.add(&fresh.t2, "rival", "*.play.victim.com").await;
    assert_eq!(st, 200);
    let (st, v) = fresh.add(&fresh.t1, "app", "*.play.victim.com").await;
    // Not replaced while fresh — but the owner gets their own records to prove with.
    assert_eq!(st, 202, "{v}");
    assert!(v["note"].as_str().unwrap().contains("proves DNS"), "{v}");

    // Takeover grace of zero: the squat is immediately stale.
    let limits = WildcardLimits {
        pending_takeover_secs: 0,
        ..WildcardLimits::default()
    };
    let h = spawn_with("squat-stale", WildcardSupport::PlainHttp, limits).await;
    let (st, _) = h.add(&h.t2, "rival", "*.play.victim.com").await;
    assert_eq!(st, 200);
    let (st, a) = h.add(&h.t1, "app", "*.play.victim.com").await;
    assert_eq!(st, 200, "{a}");
    // The squatter's claim is gone. It may still try to prove over the owner's pending
    // row — but its own proof isn't in DNS, so it fails and the row stays the owner's.
    let (st, _) = h.verify(&h.t2, "rival", "*.play.victim.com").await;
    assert_eq!(st, 400);
    assert_eq!(
        h.store
            .get_domain("*.play.victim.com")
            .unwrap()
            .unwrap()
            .tenant_id,
        "tenant-1"
    );
    let token = a["verification"]["value"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.play.victim.com", "TXT", &token);
    let (st, v) = h.verify(&h.t1, "app", "*.play.victim.com").await;
    assert_eq!(st, 200, "{v}");
    // Verified rows are never replaceable.
    let (st, _) = h.add(&h.t2, "rival", "*.play.victim.com").await;
    assert_eq!(st, 409);
}

/// Review a3: a squatter bot re-taking the pending row every grace period used to rotate
/// the owner's token + ACME label, invalidating their published records. Proofs are now
/// deterministic per (tenant, host), and verify lets the owner's proof win over a foreign
/// pending row — so the owner's records never change and ping-pong gets the squatter
/// nothing.
#[tokio::test]
async fn squat_ping_pong_cannot_rotate_the_owners_records_and_proof_wins() {
    let limits = WildcardLimits {
        pending_takeover_secs: 0,
        ..WildcardLimits::default()
    };
    let h = spawn_with("pingpong", dns01(), limits).await;
    let host = "*.play.victim.com";
    let records = |v: &Value| {
        (
            v["verification"]["value"].as_str().unwrap().to_string(),
            v["acme_challenge"]["cname"].as_str().unwrap().to_string(),
        )
    };

    assert_eq!(h.add(&h.t2, "rival", host).await.0, 200); // squat
    let (st, first) = h.add(&h.t1, "app", host).await; // owner takes the stale row
    assert_eq!(st, 200, "{first}");
    let mine = records(&first);
    for round in 0..3 {
        // Bot re-takes; owner re-adds: the owner's records are the same every time.
        let (st, _) = h.add(&h.t2, "rival", host).await;
        assert_eq!(st, 200, "round {round}");
        let (st, again) = h.add(&h.t1, "app", host).await;
        assert_eq!(st, 200, "round {round}: {again}");
        assert_eq!(records(&again), mine, "round {round}");
    }
    // The squatter holds the row at the moment the owner verifies: proof still wins.
    let (_, squat) = h.add(&h.t2, "rival", host).await;
    assert_ne!(records(&squat), mine, "tenants' proofs differ");
    assert_eq!(
        h.store.get_domain(host).unwrap().unwrap().tenant_id,
        "tenant-2"
    );
    h.publish("_jkbase-challenge.play.victim.com", "TXT", &mine.0);
    h.publish("_acme-challenge.play.victim.com", "CNAME", &mine.1);
    let (st, v) = h.verify(&h.t1, "app", host).await;
    assert_eq!(st, 200, "{v}");
    let row = h.store.get_domain(host).unwrap().unwrap();
    assert_eq!(
        (row.tenant_id.as_str(), row.project_id.as_str(), row.status),
        ("tenant-1", "app", DomainStatus::Active)
    );
    assert_eq!(row.token, mine.0);
    // …and the squatter's proof, absent from DNS, never could have.
    assert_eq!(h.verify(&h.t2, "rival", host).await.0, 404);
    assert_eq!(h.add(&h.t2, "rival", host).await.0, 409);
}

/// With the default grace, a fresh foreign pending claim isn't replaced — but the owner
/// still gets their (deterministic) records (202) and wins by proving DNS.
#[tokio::test]
async fn a_fresh_squat_returns_the_owners_records_and_proof_wins() {
    let h = spawn("fresh-squat", WildcardSupport::PlainHttp).await;
    assert_eq!(h.add(&h.t2, "rival", "*.play.victim.com").await.0, 200);
    let (st, v) = h.add(&h.t1, "app", "*.play.victim.com").await;
    assert_eq!(st, 202, "{v}");
    assert!(v["note"].as_str().unwrap().contains("proves DNS"), "{v}");
    let token = v["verification"]["value"].as_str().unwrap().to_string();
    h.publish("_jkbase-challenge.play.victim.com", "TXT", &token);
    let (st, v) = h.verify(&h.t1, "app", "*.play.victim.com").await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        h.store
            .get_domain("*.play.victim.com")
            .unwrap()
            .unwrap()
            .tenant_id,
        "tenant-1"
    );
    // A third party can't ride the takeover path without its own proof.
    let (st, _) = h.verify(&h.t2, "rival", "*.play.victim.com").await;
    assert_eq!(st, 404);
}

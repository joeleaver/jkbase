use super::*;

#[test]
fn wildcard_claims_are_capped_and_stale_foreign_pending_is_replaceable() {
    let (store, path) = tmp_db();
    let limits = WildcardLimits {
        max_pending_per_tenant: 2,
        max_per_tenant: 3,
        pending_takeover_secs: 600,
    };
    // Each tenant claims for its own live project (a claim needs one; see the ProjectGone test).
    for t in ["t1", "t2", "t3", "t4"] {
        project(&store, &format!("p-{t}"), t);
    }
    let at = |host: &str, tenant: &str, created_at: u64| DomainRecord {
        created_at,
        ..wildcard(host, &format!("p-{tenant}"), tenant, DomainStatus::Pending)
    };
    let claim = |r: &DomainRecord, now| store.claim_wildcard(r, &limits, now).unwrap();

    // Squatter t2 claims the victim's name.
    assert!(matches!(
        claim(&at("*.play.victim.com", "t2", 1000), 1000),
        WildcardClaim::Claimed
    ));
    // While fresh it holds (the real owner gets 409, not a silent bump)…
    assert!(matches!(
        claim(&at("*.play.victim.com", "t1", 1300), 1300),
        WildcardClaim::Taken(_)
    ));
    // …once stale, the owner takes it over.
    match claim(&at("*.play.victim.com", "t1", 1600), 1600) {
        WildcardClaim::Replaced(prev) => assert_eq!(prev.tenant_id, "t2"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        store
            .get_domain("*.play.victim.com")
            .unwrap()
            .unwrap()
            .tenant_id,
        "t1"
    );
    // The owner's own pending row is never "replaced" by the owner…
    assert!(matches!(
        claim(&at("*.play.victim.com", "t1", 9999), 9999),
        WildcardClaim::Taken(_)
    ));
    // …and an ACTIVE row is never replaceable.
    store
        .save_domain(&wildcard(
            "*.play.victim.com",
            "p-t1",
            "t1",
            DomainStatus::Active,
        ))
        .unwrap();
    assert!(matches!(
        claim(&at("*.play.victim.com", "t2", 99_999), 99_999),
        WildcardClaim::Taken(_)
    ));

    // Caps: t3 may hold 2 pending, then must verify; 3 in total.
    assert!(matches!(
        claim(&at("*.a.t3.com", "t3", 0), 0),
        WildcardClaim::Claimed
    ));
    assert!(matches!(
        claim(&at("*.b.t3.com", "t3", 0), 0),
        WildcardClaim::Claimed
    ));
    assert!(matches!(
        claim(&at("*.c.t3.com", "t3", 0), 0),
        WildcardClaim::PendingCapReached
    ));
    store
        .save_domain(&wildcard("*.a.t3.com", "p-t3", "t3", DomainStatus::Active))
        .unwrap();
    assert!(matches!(
        claim(&at("*.c.t3.com", "t3", 0), 0),
        WildcardClaim::Claimed
    ));
    store
        .save_domain(&wildcard("*.b.t3.com", "p-t3", "t3", DomainStatus::Active))
        .unwrap();
    assert!(matches!(
        claim(&at("*.d.t3.com", "t3", 0), 0),
        WildcardClaim::TotalCapReached
    ));
    // A takeover counts against the TAKER's caps too.
    assert!(matches!(
        claim(&at("*.x.t4.com", "t4", 0), 0),
        WildcardClaim::Claimed
    ));
    assert!(matches!(
        claim(&at("*.x.t4.com", "t3", 5000), 5000),
        WildcardClaim::TotalCapReached
    ));
    let _ = std::fs::remove_file(&path);
}

/// An add-domain whose ownership check ran before the project was deleted (and the slug
/// re-registered by another tenant) must not land its claim: the claim re-checks the project
/// and its owner inside its own write txn.
#[test]
fn a_domain_claim_racing_the_projects_delete_never_lands() {
    let (store, path) = tmp_db();
    let limits = WildcardLimits::default();
    // t1 owned `app` when its add-domain handler checked; since then the project was deleted
    // and `app` re-registered by t2.
    project(&store, "app", "t1");
    store.tombstone_project("app").unwrap().unwrap();
    let exact = domain("docs.example.com", "app", "t1", DomainStatus::Pending);
    let wild = wildcard("*.play.example.com", "app", "t1", DomainStatus::Pending);
    // Tombstoned (cleanup pending): no row to claim for.
    assert_eq!(
        store.claim_project_domain(&exact).unwrap(),
        ProjectDomainClaim::ProjectGone
    );
    assert!(matches!(
        store.claim_wildcard(&wild, &limits, 0).unwrap(),
        WildcardClaim::ProjectGone
    ));
    // Re-registered by another tenant: still not t1's.
    store.clear_project_tombstone("app").unwrap();
    project(&store, "app", "t2");
    assert_eq!(
        store.claim_project_domain(&exact).unwrap(),
        ProjectDomainClaim::ProjectGone
    );
    assert!(matches!(
        store.claim_wildcard(&wild, &limits, 0).unwrap(),
        WildcardClaim::ProjectGone
    ));
    assert!(store.get_domain("docs.example.com").unwrap().is_none());
    assert!(store.get_domain("*.play.example.com").unwrap().is_none());
    assert!(store.list_domains_for_project("app").unwrap().is_empty());
    // The live owner's claims land.
    let mine = domain("docs.example.com", "app", "t2", DomainStatus::Pending);
    assert_eq!(
        store.claim_project_domain(&mine).unwrap(),
        ProjectDomainClaim::Claimed
    );
    assert_eq!(
        store.claim_project_domain(&mine).unwrap(),
        ProjectDomainClaim::Taken
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn exclusive_activation_refuses_overlap_and_stale_claims() {
    let (store, path) = tmp_db();
    let w = wildcard("*.sub.example.com", "a", "t1", DomainStatus::Pending);
    store.claim_domain(&w).unwrap();
    let conflicts = vec!["sub.example.com".to_string()];

    // A PENDING exact claim by another tenant proves nothing → no block.
    store
        .claim_domain(&domain("sub.example.com", "b", "t2", DomainStatus::Pending))
        .unwrap();
    assert_eq!(
        store.activate_domain_exclusive(&w, &conflicts).unwrap(),
        Activation::Activated
    );
    assert_eq!(
        store
            .get_domain("*.sub.example.com")
            .unwrap()
            .unwrap()
            .status,
        DomainStatus::Active
    );
    // Already active → the (now stale) pending copy can't be re-applied.
    assert_eq!(
        store.activate_domain_exclusive(&w, &conflicts).unwrap(),
        Activation::Stale
    );

    // Once the other tenant's exact base is VERIFIED, activation is refused and
    // nothing is written.
    store.save_domain(&w).unwrap(); // back to pending
    store
        .save_domain(&domain("sub.example.com", "b", "t2", DomainStatus::Active))
        .unwrap();
    assert_eq!(
        store.activate_domain_exclusive(&w, &conflicts).unwrap(),
        Activation::Conflict
    );
    assert_eq!(
        store
            .get_domain("*.sub.example.com")
            .unwrap()
            .unwrap()
            .status,
        DomainStatus::Pending
    );

    // Removed while verify awaited DNS → Stale, and NOT resurrected.
    let e = domain("e.example.com", "a", "t1", DomainStatus::Pending);
    store.claim_domain(&e).unwrap();
    store.remove_domain("e.example.com").unwrap();
    assert_eq!(
        store.activate_domain_exclusive(&e, &[]).unwrap(),
        Activation::Stale
    );
    assert!(store.get_domain("e.example.com").unwrap().is_none());
    // Re-claimed by someone else meanwhile → Stale, their row untouched.
    let theirs = DomainRecord {
        token: "other".into(),
        ..domain("e.example.com", "b", "t2", DomainStatus::Pending)
    };
    store.claim_domain(&theirs).unwrap();
    assert_eq!(
        store.activate_domain_exclusive(&e, &[]).unwrap(),
        Activation::Stale
    );
    let row = store.get_domain("e.example.com").unwrap().unwrap();
    assert_eq!(
        (row.tenant_id.as_str(), row.status),
        ("t2", DomainStatus::Pending)
    );
    let _ = std::fs::remove_file(&path);
}

/// Review a4: the per-tenant order budget is keyed by TENANT and persisted, so
/// removing / re-adding domains or restarting the server refunds nothing.
#[test]
fn tenant_order_budget_is_persisted_and_slides() {
    let (store, path) = tmp_db();
    let budget = AcmeOrderBudget {
        max_orders: 3,
        window_secs: 1000,
        ..AcmeOrderBudget::default()
    };
    for t in [10, 20, 30] {
        assert_eq!(
            store.charge_tenant_acme_order("t1", t, &budget).unwrap(),
            None
        );
    }
    // Full: the next slot frees when the OLDEST order leaves the window.
    assert_eq!(
        store.charge_tenant_acme_order("t1", 40, &budget).unwrap(),
        Some(1010)
    );
    assert_eq!(
        store.tenant_acme_retry_at("t1", 40, &budget).unwrap(),
        Some(1010)
    );
    // A denied attempt isn't charged (the retry time doesn't move).
    assert_eq!(
        store.charge_tenant_acme_order("t1", 50, &budget).unwrap(),
        Some(1010)
    );
    // Other tenants are independent.
    assert_eq!(store.tenant_acme_retry_at("t2", 40, &budget).unwrap(), None);
    // Survives a restart (reopen the same file).
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.tenant_acme_retry_at("t1", 500, &budget).unwrap(),
        Some(1010)
    );
    // Slides: once the oldest ages out, exactly one more fits.
    assert_eq!(
        store.charge_tenant_acme_order("t1", 1010, &budget).unwrap(),
        None
    );
    assert_eq!(
        store.charge_tenant_acme_order("t1", 1011, &budget).unwrap(),
        Some(1020)
    );
    let _ = std::fs::remove_file(&path);
}

/// Review N2: one tenant's fair share of the global per-3h bucket is capped on top of
/// its daily budget; the retry time is when BOTH windows have room.
#[test]
fn tenant_fair_share_caps_bursts_within_the_daily_budget() {
    let (store, path) = tmp_db();
    let budget = AcmeOrderBudget {
        max_orders: 20,
        window_secs: 86_400,
        share_max: 3,
        share_window_secs: 100,
    };
    for t in [0, 1, 2] {
        assert_eq!(
            store.charge_tenant_acme_order("t1", t, &budget).unwrap(),
            None
        );
    }
    // Share exhausted long before the daily budget: wait for the oldest to leave the
    // share window, then exactly one more fits.
    assert_eq!(
        store.charge_tenant_acme_order("t1", 3, &budget).unwrap(),
        Some(100)
    );
    assert_eq!(
        store.charge_tenant_acme_order("t1", 100, &budget).unwrap(),
        None
    );
    assert_eq!(
        store.charge_tenant_acme_order("t1", 100, &budget).unwrap(),
        Some(101)
    );
    // When the daily budget is the tighter one, its (later) retry time wins.
    let tight = AcmeOrderBudget {
        max_orders: 4,
        ..budget.clone()
    };
    assert_eq!(
        store.tenant_acme_retry_at("t1", 150, &tight).unwrap(),
        Some(86_400)
    );
    let _ = std::fs::remove_file(&path);
}

/// Proof-wins takeover: activation replaces ANOTHER tenant's pending row with the
/// verifier's claim — only while that pending row is unchanged, and within the
/// verifier's wildcard cap.
#[test]
fn proof_takeover_replaces_only_the_foreign_pending_row_it_read() {
    let (store, path) = tmp_db();
    let squat = wildcard("*.v.example.com", "p2", "t2", DomainStatus::Pending);
    store.claim_domain(&squat).unwrap();
    let mine = DomainRecord {
        token: "mine".into(),
        ..wildcard("*.v.example.com", "p1", "t1", DomainStatus::Pending)
    };
    // Over the verifier's cap → refused, nothing written.
    store
        .claim_domain(&wildcard(
            "*.other.example.com",
            "p1",
            "t1",
            DomainStatus::Active,
        ))
        .unwrap();
    assert_eq!(
        store.activate_claim(&squat, &mine, &[], Some(1)).unwrap(),
        Activation::OverCap
    );
    assert_eq!(
        store
            .get_domain("*.v.example.com")
            .unwrap()
            .unwrap()
            .tenant_id,
        "t2"
    );
    // The squat row changed since it was read → Stale.
    let moved = DomainRecord {
        token: "rotated".into(),
        ..squat.clone()
    };
    store.save_domain(&moved).unwrap();
    assert_eq!(
        store.activate_claim(&squat, &mine, &[], Some(20)).unwrap(),
        Activation::Stale
    );
    // Unchanged → the verifier's claim replaces it, Active.
    assert_eq!(
        store.activate_claim(&moved, &mine, &[], Some(20)).unwrap(),
        Activation::Activated
    );
    let row = store.get_domain("*.v.example.com").unwrap().unwrap();
    assert_eq!(
        (row.tenant_id.as_str(), row.token.as_str(), row.status),
        ("t1", "mine", DomainStatus::Active)
    );
    let _ = std::fs::remove_file(&path);
}

/// Review N1: releasing a VERIFIED wildcard — by removal, project delete (which
/// removes each row) or the boot purge of an orphan — rotates its owner's claim-proof
/// generation; releasing a pending one never does.
#[test]
fn claim_generation_rotates_only_on_verified_wildcard_release() {
    let (store, path) = tmp_db();
    let g = |t: &str, h: &str| store.claim_generation(t, h).unwrap();
    store
        .claim_domain(&wildcard(
            "*.p.example.com",
            "a",
            "t1",
            DomainStatus::Pending,
        ))
        .unwrap();
    store.remove_domain("*.p.example.com").unwrap();
    assert_eq!(g("t1", "*.p.example.com"), 0);

    store
        .claim_domain(&wildcard(
            "*.p.example.com",
            "a",
            "t1",
            DomainStatus::Active,
        ))
        .unwrap();
    store.remove_domain("*.p.example.com").unwrap();
    assert_eq!(g("t1", "*.p.example.com"), 1);
    assert_eq!(g("t2", "*.p.example.com"), 0);
    // Exact hosts have random per-claim tokens; nothing to rotate.
    store
        .claim_domain(&domain("x.example.com", "a", "t1", DomainStatus::Active))
        .unwrap();
    store.remove_domain("x.example.com").unwrap();
    assert_eq!(g("t1", "x.example.com"), 0);

    // An Active orphan purged at boot rotates too (its project "zz" is gone).
    store
        .claim_domain(&wildcard(
            "*.o.example.com",
            "zz",
            "t1",
            DomainStatus::Active,
        ))
        .unwrap();
    assert_eq!(store.purge_invalid_domain_rows().unwrap(), 1);
    assert_eq!(g("t1", "*.o.example.com"), 1);
    // Survives a restart.
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.claim_generation("t1", "*.p.example.com").unwrap(), 1);
    let _ = std::fs::remove_file(&path);
}

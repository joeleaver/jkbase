use super::*;

#[test]
fn claim_is_atomic_and_unique() {
    let (store, path) = tmp_db();
    assert!(
        store
            .claim_domain(&domain("docs", "a", "t1", DomainStatus::Active))
            .unwrap()
    );
    // Second claim of the same host fails, even for a different tenant.
    assert!(
        !store
            .claim_domain(&domain("docs", "b", "t2", DomainStatus::Active))
            .unwrap()
    );
    assert_eq!(store.get_domain("docs").unwrap().unwrap().project_id, "a");

    // Reserved labels are never available; free labels are.
    assert!(!store.host_key_available("api").unwrap());
    assert!(!store.host_key_available("docs").unwrap()); // taken
    assert!(store.host_key_available("blog").unwrap());

    let _ = std::fs::remove_file(&path);
}

/// Byte-exact `DomainRecord` rows as the pre-wildcard binary wrote them (serde_json,
/// field order as declared, no `acme_delegation`).
const PRE_WILDCARD_ROWS: &[(&str, &str)] = &[
    (
        "docs.example.com",
        r#"{"host":"docs.example.com","project_id":"a","tenant_id":"t1","site":"blog","kind":"custom","status":"active","token":"jkb_x","created_at":5}"#,
    ),
    (
        "a",
        r#"{"host":"a","project_id":"a","tenant_id":"t1","site":null,"kind":"subdomain","status":"active","token":"","created_at":0}"#,
    ),
    (
        "pending.example.com",
        r#"{"host":"pending.example.com","project_id":"a","tenant_id":"t1","site":null,"kind":"custom","status":"pending","token":"jkb_y","created_at":7}"#,
    ),
];

#[test]
fn a_pre_wildcard_store_loads_unchanged() {
    // Build the store file the way the old binary left it: raw rows straight into
    // the DOMAINS table, before `Store::open` (the new code) ever touches it.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("jkbase-store-prewild-{nanos}.redb"));
    {
        let db = Database::create(&path).unwrap();
        let txn = db.begin_write().unwrap();
        {
            let mut t = txn.open_table(DOMAINS).unwrap();
            for (k, v) in PRE_WILDCARD_ROWS {
                t.insert(*k, v.as_bytes()).unwrap();
            }
        }
        txn.commit().unwrap();
    }
    let store = Store::open(&path).unwrap();

    let mut all = store.list_all_domains().unwrap();
    all.sort_by(|a, b| a.host.cmp(&b.host));
    assert_eq!(all.len(), 3);
    let docs = store.get_domain("docs.example.com").unwrap().unwrap();
    assert_eq!(docs.kind, DomainKind::Custom);
    assert_eq!(docs.status, DomainStatus::Active);
    assert_eq!(docs.site.as_deref(), Some("blog"));
    assert_eq!(docs.acme_delegation, None);
    assert_eq!(docs.target().acme_delegation, None);
    assert_eq!(docs.ownership_name(), "docs.example.com");
    let label = store.get_domain("a").unwrap().unwrap();
    assert_eq!(label.kind, DomainKind::Subdomain);

    // Exact records re-serialize byte-identically, so a rollback reads them as before.
    for (k, v) in PRE_WILDCARD_ROWS {
        let r = store.get_domain(k).unwrap().unwrap();
        assert_eq!(serde_json::to_string(&r).unwrap(), *v);
    }
    let _ = std::fs::remove_file(&path);
}

/// Every DOMAINS row, decoded the way origin/main (pre-wildcard) decodes it: a
/// `DomainKind` with NO catch-all. A rollback binary builds its whole domain map
/// from these, so every one must decode.
fn decode_domains_like_a_pre_wildcard_binary(store: &Store) -> Vec<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum OldKind {
        Subdomain,
        Custom,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum OldStatus {
        Pending,
        Active,
    }
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct OldRecord {
        host: String,
        project_id: String,
        tenant_id: String,
        site: Option<String>,
        kind: OldKind,
        status: OldStatus,
        token: String,
        created_at: u64,
    }
    let txn = store.db.begin_read().unwrap();
    let t = txn.open_table(DOMAINS).unwrap();
    t.iter()
        .unwrap()
        .map(|e| {
            let (_k, v) = e.unwrap();
            serde_json::from_slice::<OldRecord>(v.value())
                .expect("a pre-wildcard binary must decode every DOMAINS row")
                .host
        })
        .collect()
}

#[test]
fn wildcards_live_where_a_rollback_binary_never_looks() {
    let (store, path) = tmp_db();
    store
        .claim_domain(&domain("docs.example.com", "a", "t1", DomainStatus::Active))
        .unwrap();
    let w = wildcard("*.play.develup.win", "a", "t1", DomainStatus::Active);
    assert!(store.claim_domain(&w).unwrap());
    // A kind/table mismatch is refused outright.
    let mut bad = w.clone();
    bad.kind = DomainKind::Custom;
    assert!(store.claim_domain(&bad).is_err());

    // The new binary sees both …
    let back = store.get_domain("*.play.develup.win").unwrap().unwrap();
    assert_eq!(back.kind, DomainKind::Wildcard);
    assert_eq!(back.ownership_name(), "play.develup.win");
    assert_eq!(store.list_all_domains().unwrap().len(), 2);
    // … while DOMAINS holds only rows the old binary decodes: no wildcard there.
    assert_eq!(
        decode_domains_like_a_pre_wildcard_binary(&store),
        vec!["docs.example.com".to_string()]
    );
    assert!(store.remove_domain("*.play.develup.win").unwrap());
    assert!(store.get_domain("*.play.develup.win").unwrap().is_none());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn unknown_kinds_and_misfiled_rows_never_route() {
    let (store, path) = tmp_db();
    let raw = |key: &str, json: &[u8]| {
        let txn = store.db.begin_write().unwrap();
        {
            let mut t = txn.open_table(DOMAINS).unwrap();
            t.insert(key, json).unwrap();
        }
        txn.commit().unwrap();
    };
    // A kind from a FUTURE binary decodes (serde(other)) but is not listed.
    raw(
        "x.example.com",
        br#"{"host":"x.example.com","project_id":"b","tenant_id":"t2","site":null,"kind":"hologram","status":"active","token":"","created_at":0}"#,
    );
    assert_eq!(
        store.get_domain("x.example.com").unwrap().unwrap().kind,
        DomainKind::Unknown
    );
    // What a pre-wildcard binary's grandfathering writes for a cached `*.x`: a
    // proof-less ACTIVE custom row keyed `*.x` in DOMAINS. Never listed.
    raw(
        "*.victim.com",
        br#"{"host":"*.victim.com","project_id":"b","tenant_id":"t2","site":null,"kind":"custom","status":"active","token":"","created_at":0}"#,
    );
    assert!(store.list_all_domains().unwrap().is_empty());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn boot_purge_drops_proofless_star_rows_orphans_and_cached_stars() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    project(&store, "b", "t2");
    // Grandfathered proof-less `*` row (rollback residue) in DOMAINS.
    let txn = store.db.begin_write().unwrap();
    {
        let mut t = txn.open_table(DOMAINS).unwrap();
        t.insert(
            "*.victim.com",
            br#"{"host":"*.victim.com","project_id":"b","tenant_id":"t2","site":null,"kind":"custom","status":"active","token":"","created_at":0}"#.as_slice(),
        )
        .unwrap();
    }
    txn.commit().unwrap();
    // A live wildcard, one whose project was deleted by an old binary, and one whose
    // project id was since re-created by a different tenant.
    store
        .claim_domain(&wildcard(
            "*.ok.example.com",
            "a",
            "t1",
            DomainStatus::Active,
        ))
        .unwrap();
    store
        .claim_domain(&wildcard(
            "*.gone.example.com",
            "zz",
            "t1",
            DomainStatus::Active,
        ))
        .unwrap();
    store
        .claim_domain(&wildcard(
            "*.moved.example.com",
            "b",
            "t1",
            DomainStatus::Active,
        ))
        .unwrap();
    let mut p = store.get_project("b").unwrap().unwrap();
    p.domains = vec!["*.victim.com".into(), "docs.example.com".into()];
    store.update_project(&p).unwrap();

    assert_eq!(store.purge_invalid_domain_rows().unwrap(), 3);
    let hosts: Vec<String> = store
        .list_all_domains()
        .unwrap()
        .into_iter()
        .map(|d| d.host)
        .collect();
    assert_eq!(hosts, vec!["*.ok.example.com".to_string()]);
    assert_eq!(
        store.get_project("b").unwrap().unwrap().domains,
        vec!["docs.example.com".to_string()]
    );
    // Idempotent.
    assert_eq!(store.purge_invalid_domain_rows().unwrap(), 0);
    let _ = std::fs::remove_file(&path);
}

/// Review a1: a `DomainStatus` from a newer binary must decode (never route, never be
/// activated), and the boot purge must KEEP rows it can't decode, not delete them.
#[test]
fn future_statuses_decode_and_undecodable_rows_survive_the_purge() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    let raw = |key: &str, json: &[u8]| {
        let txn = store.db.begin_write().unwrap();
        {
            let mut t = txn.open_table(WILDCARD_DOMAINS).unwrap();
            t.insert(key, json).unwrap();
        }
        txn.commit().unwrap();
    };
    raw(
        "*.future.example.com",
        br#"{"host":"*.future.example.com","project_id":"a","tenant_id":"t1","site":null,"kind":"wildcard","status":"suspended","token":"t","created_at":0}"#,
    );
    raw("*.garbled.example.com", b"{not json");
    let r = store.get_domain("*.future.example.com").unwrap().unwrap();
    assert_eq!(r.status, DomainStatus::Unknown);
    // Never activatable (only Pending flips) …
    assert_eq!(
        store.activate_domain_exclusive(&r, &[]).unwrap(),
        Activation::Stale
    );
    // … never routed (boot only maps Active) …
    assert!(
        store
            .list_all_domains()
            .unwrap()
            .iter()
            .all(|d| d.status != DomainStatus::Active)
    );
    // … and the purge keeps both rows: its owner still exists, and an undecodable
    // row may be a newer binary's data surviving a rollback.
    assert_eq!(store.purge_invalid_domain_rows().unwrap(), 0);
    let txn = store.db.begin_read().unwrap();
    let t = txn.open_table(WILDCARD_DOMAINS).unwrap();
    assert!(t.get("*.garbled.example.com").unwrap().is_some());
    assert!(t.get("*.future.example.com").unwrap().is_some());
    drop(t);
    drop(txn);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn domain_claim_secret_is_minted_once_and_kept() {
    let (store, path) = tmp_db();
    let a = store.domain_claim_secret().unwrap();
    assert_eq!(a.len(), 32);
    assert_eq!(store.domain_claim_secret().unwrap(), a);
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.domain_claim_secret().unwrap(), a);
    let (other, path2) = tmp_db();
    assert_ne!(other.domain_claim_secret().unwrap(), a);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&path2);
}

#[test]
fn active_filter_and_purge_per_project() {
    let (store, path) = tmp_db();
    store
        .claim_domain(&domain("blog", "a", "t1", DomainStatus::Active))
        .unwrap();
    store
        .claim_domain(&domain(
            "docs.example.com",
            "a",
            "t1",
            DomainStatus::Pending,
        ))
        .unwrap();
    store
        .claim_domain(&domain("other", "b", "t2", DomainStatus::Active))
        .unwrap();

    let all_a = store.list_domains_for_project("a").unwrap();
    assert_eq!(all_a.len(), 2);
    let active_a = store.list_active_domains_for_project("a").unwrap();
    assert_eq!(active_a.len(), 1);
    assert_eq!(active_a[0].host, "blog");

    // Purge project a's domains (delete_project path).
    for d in store.list_domains_for_project("a").unwrap() {
        store.remove_domain(&d.host).unwrap();
    }
    assert!(store.list_domains_for_project("a").unwrap().is_empty());
    assert!(store.get_domain("other").unwrap().is_some()); // b untouched

    let _ = std::fs::remove_file(&path);
}

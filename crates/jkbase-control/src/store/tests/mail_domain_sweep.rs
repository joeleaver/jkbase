//! Mail domain sweeps and caps: never-verified rows expire, only publishing rows fill the
//! platform's ceiling, and an unreadable row is skipped by everything, never collected.

use super::mail::{added, key, setup, variant};
use super::*;
use crate::mail::dkim::Selector;
use crate::store::test_support::put_raw_mail_rows;

/// `n` rows of `status` for other tenants, written directly (the ceiling is platform-wide).
fn fill(store: &Store, n: usize, status: MailDomainStatus) {
    let txn = store.db.begin_write().unwrap();
    {
        let mut mail = txn.open_table(MAIL_DOMAINS).unwrap();
        for i in 0..n {
            let md = MailDomain {
                domain: format!("fill{i}.example.org"),
                dom_id: format!("dom-fill-{i}"),
                project_id: format!("p{i}"),
                tenant_id: format!("other{}", i % 100),
                status,
                created_unix: 1,
                verified_unix: None,
                generation: None,
            };
            let row = serde_json::to_vec(&md).unwrap();
            mail.insert(md.domain.as_str(), row.as_slice()).unwrap();
        }
    }
    txn.commit().unwrap();
}

/// M1 review: pending rows never expired yet held tenant-cap slots (and the global ceiling)
/// forever. A week unverified, the row goes and its slot is free again; a verified one stays.
#[test]
fn a_never_verified_mail_domain_expires() {
    let (store, path) = tmp_db();
    let t0 = 1_000u64;
    setup(&store, "a", "t1", "p.example.com");
    setup(&store, "a", "t1", "v.example.com");
    let pending = added(
        store
            .add_mail_domain("p.example.com", "a", "t1", t0)
            .unwrap(),
    );
    let v = added(
        store
            .add_mail_domain("v.example.com", "a", "t1", t0)
            .unwrap(),
    );
    assert_eq!(
        store
            .verify_mail_domain(&v, key(Selector::Jk1, "k"), t0)
            .unwrap(),
        MailDomainWrite::Done
    );
    let ttl = Store::PENDING_MAIL_DOMAIN_TTL_SECS;
    assert!(store.gc_mail_domains(t0 + ttl - 1).unwrap().is_empty());
    let gone = store.gc_mail_domains(t0 + ttl).unwrap();
    assert_eq!(gone.len(), 1);
    assert_eq!(gone[0].dom_id, pending.dom_id);
    assert!(store.get_mail_domain("p.example.com").unwrap().is_none());
    assert!(store.get_mail_domain("v.example.com").unwrap().is_some());
    assert_eq!(
        store.list_mail_domains("a").unwrap().len(),
        1,
        "index entry gone too"
    );
    // The tenant may add it again, under a fresh dom_id.
    let again = added(
        store
            .add_mail_domain("p.example.com", "a", "t1", t0 + ttl)
            .unwrap(),
    );
    assert_ne!(again.dom_id, pending.dom_id);
    let _ = std::fs::remove_file(&path);
}

/// Pending rows publish nothing, so free accounts adding (never verifying) can't fill the
/// platform's ceiling; the ceiling binds where a row starts publishing.
#[test]
fn only_publishing_rows_fill_the_platform_ceiling() {
    let (store, path) = tmp_db();
    fill(
        &store,
        Store::MAX_MAIL_DOMAINS_TOTAL,
        MailDomainStatus::Pending,
    );
    setup(&store, "a", "t1", "a.example.com");
    let md = added(
        store
            .add_mail_domain("a.example.com", "a", "t1", 5)
            .unwrap(),
    );
    let _ = std::fs::remove_file(&path);

    let (store, path) = tmp_db();
    setup(&store, "a", "t1", "a.example.com");
    setup(&store, "a", "t1", "b.example.com");
    let md2 = added(
        store
            .add_mail_domain("a.example.com", "a", "t1", 5)
            .unwrap(),
    );
    fill(
        &store,
        Store::MAX_MAIL_DOMAINS_TOTAL,
        MailDomainStatus::Verified,
    );
    assert_eq!(
        store
            .verify_mail_domain(&md2, key(Selector::Jk1, "k"), 6)
            .unwrap(),
        MailDomainWrite::Full,
        "verify is where the ceiling binds"
    );
    assert_eq!(
        store
            .get_mail_domain("a.example.com")
            .unwrap()
            .unwrap()
            .status,
        MailDomainStatus::Pending
    );
    assert_eq!(
        variant(
            &store
                .add_mail_domain("b.example.com", "a", "t1", 6)
                .unwrap()
        ),
        "LimitReached"
    );
    let _ = (md, std::fs::remove_file(&path));
}

/// M1 review: one undecodable mail domain or DKIM row aborted every reconcile pass and every
/// tenant's add. Now it is logged and skipped by each, counted as unreadable, never collected.
#[test]
fn an_unreadable_row_is_skipped_and_kept() {
    let (store, path) = tmp_db();
    setup(&store, "a", "t1", "a.example.com");
    let md = added(
        store
            .add_mail_domain("a.example.com", "a", "t1", 1)
            .unwrap(),
    );
    store
        .verify_mail_domain(&md, key(Selector::Jk1, "k"), 2)
        .unwrap();
    put_raw_mail_rows(&store, "bad.example.com", "dom-bad", b"\xffnot json");

    setup(&store, "a", "t1", "c.example.com");
    added(
        store
            .add_mail_domain("c.example.com", "a", "t1", 3)
            .unwrap(),
    );
    let set = store.list_publishable_mail_domains().unwrap();
    assert_eq!(set.domains.len(), 1);
    assert_eq!(set.unreadable, 1);
    assert_eq!(store.retire_expired_dkim(u64::MAX).unwrap(), 0);
    assert!(
        store
            .gc_mail_domains(u64::MAX / 2)
            .unwrap()
            .iter()
            .all(|d| d.domain == "c.example.com")
    );
    let txn = store.db.begin_read().unwrap();
    assert!(
        txn.open_table(MAIL_DOMAINS)
            .unwrap()
            .get("bad.example.com")
            .unwrap()
            .is_some(),
        "never collected"
    );
    let _ = std::fs::remove_file(&path);
}

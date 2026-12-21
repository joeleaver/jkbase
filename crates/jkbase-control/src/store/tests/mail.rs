//! Mail domains, DKIM key lifecycle and mail keys: binding, caps, takeover and teardown.

use super::*;
use crate::mail::dkim::{DkimKey, Selector};

/// A stand-in key: the store never parses key material, so tests skip RSA generation.
pub(super) fn key(selector: Selector, tag: &str) -> DkimKey {
    DkimKey {
        selector,
        private_pkcs8_b64: format!("priv-{tag}"),
        public_spki_b64: format!("pub-{tag}"),
        created_unix: 1,
    }
}

/// Project `p` of tenant `t`, approved for mail (MB2) and outbound (D11), with `host` as an
/// Active custom domain.
pub(super) fn setup(store: &Store, p: &str, t: &str, host: &str) {
    if store.get_project(p).unwrap().is_none() {
        project(store, p, t);
    }
    store.approve_mail(p, "", 1).unwrap();
    if store.get_mail_outbound(p).unwrap().is_none() {
        store.request_mail_outbound(p, t, "", 1).unwrap();
        store.approve_mail_outbound(p, 1).unwrap();
    }
    assert!(store.claim_domain(&domain(host, p, t, DomainStatus::Active)).unwrap());
}

pub(super) fn added(r: MailDomainAdd) -> MailDomain {
    match r {
        MailDomainAdd::Added(md) => md,
        other => panic!("expected Added, got {}", variant(&other)),
    }
}

pub(super) fn variant(r: &MailDomainAdd) -> &'static str {
    match r {
        MailDomainAdd::Added(_) => "Added",
        MailDomainAdd::AlreadyAdded(_) => "AlreadyAdded",
        MailDomainAdd::NotEligible => "NotEligible",
        MailDomainAdd::ProjectGone => "ProjectGone",
        MailDomainAdd::NotApproved => "NotApproved",
        MailDomainAdd::LimitReached(_) => "LimitReached",
    }
}

#[test]
fn only_an_active_custom_domain_of_the_tenants_own_project_is_eligible() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    project(&store, "b", "t2");
    store.approve_mail("a", "", 1).unwrap();
    // Not a domain of the project at all.
    assert_eq!(variant(&store.add_mail_domain("x.example.com", "a", "t1", 1).unwrap()), "NotEligible");
    // Pending custom domain.
    store.claim_domain(&domain("p.example.com", "a", "t1", DomainStatus::Pending)).unwrap();
    assert_eq!(variant(&store.add_mail_domain("p.example.com", "a", "t1", 1).unwrap()), "NotEligible");
    // A subdomain of the platform (kind Subdomain).
    store.claim_domain(&domain("docs", "a", "t1", DomainStatus::Active)).unwrap();
    assert_eq!(variant(&store.add_mail_domain("docs", "a", "t1", 1).unwrap()), "NotEligible");
    // Another tenant's domain, through the other tenant's project id or our own.
    setup(&store, "b", "t2", "b.example.com");
    assert_eq!(variant(&store.add_mail_domain("b.example.com", "a", "t1", 1).unwrap()), "NotEligible");
    assert_eq!(variant(&store.add_mail_domain("b.example.com", "b", "t1", 1).unwrap()), "ProjectGone");
    // The real thing, then idempotent.
    setup(&store, "a", "t1", "a.example.com");
    let md = added(store.add_mail_domain("a.example.com", "a", "t1", 1).unwrap());
    assert!(md.dom_id.starts_with("dom-") && md.dom_id.len() == 36);
    assert_eq!(variant(&store.add_mail_domain("a.example.com", "a", "t1", 2).unwrap()), "AlreadyAdded");
    assert_eq!(store.list_mail_domains("a").unwrap().len(), 1);
    assert!(store.list_mail_domains("b").unwrap().is_empty());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn per_project_cap_holds() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    for i in 0..Store::MAX_MAIL_DOMAINS_PER_PROJECT + 1 {
        setup(&store, "a", "t1", &format!("d{i}.example.com"));
    }
    for i in 0..Store::MAX_MAIL_DOMAINS_PER_PROJECT {
        added(store.add_mail_domain(&format!("d{i}.example.com"), "a", "t1", 1).unwrap());
    }
    let over = format!("d{}.example.com", Store::MAX_MAIL_DOMAINS_PER_PROJECT);
    assert_eq!(variant(&store.add_mail_domain(&over, "a", "t1", 1).unwrap()), "LimitReached");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn verify_rotate_promote_retire_lifecycle() {
    let (store, path) = tmp_db();
    setup(&store, "a", "t1", "a.example.com");
    let md = added(store.add_mail_domain("a.example.com", "a", "t1", 1).unwrap());
    assert!(store.list_publishable_mail_domains().unwrap().domains.is_empty(), "pending is never published");
    // Rotation before verify has nothing to rotate.
    assert!(matches!(
        store.start_dkim_rotation("a", "a.example.com", key(Selector::Jk2, "k2")).unwrap(),
        MailDomainWrite::NotFound
    ));

    // A verify racing a remove + re-add (new dom_id) is stale, never applied to the new row.
    let mut old = md.clone();
    old.dom_id = "dom-00000000000000000000000000000000".into();
    assert!(matches!(store.verify_mail_domain(&old, key(Selector::Jk1, "x"), 5).unwrap(), MailDomainWrite::Stale));
    assert!(matches!(store.verify_mail_domain(&md, key(Selector::Jk1, "k1"), 5).unwrap(), MailDomainWrite::Done));
    let pubs = store.list_publishable_mail_domains().unwrap().domains;
    assert_eq!(pubs.len(), 1);
    assert_eq!(pubs[0].dkim.as_ref().unwrap().published(), vec![(Selector::Jk1, "pub-k1")]);

    // Rotation must use the other selector, then refuses a second concurrent rotation.
    assert!(matches!(
        store.start_dkim_rotation("a", "a.example.com", key(Selector::Jk1, "bad")).unwrap(),
        MailDomainWrite::Stale
    ));
    assert!(matches!(
        store.start_dkim_rotation("b", "a.example.com", key(Selector::Jk2, "k2")).unwrap(),
        MailDomainWrite::NotFound
    ));
    assert!(matches!(
        store.start_dkim_rotation("a", "a.example.com", key(Selector::Jk2, "k2")).unwrap(),
        MailDomainWrite::Done
    ));
    assert!(matches!(
        store.start_dkim_rotation("a", "a.example.com", key(Selector::Jk2, "k3")).unwrap(),
        MailDomainWrite::Busy
    ));
    let dom = md.dom_id.as_str();
    // Not promotable until seen, and then not before the hour is up.
    assert!(!store.promote_dkim_pending(dom, "pub-k2", 10_000).unwrap());
    assert!(!store.mark_dkim_pending_visible(dom, "pub-other", 100).unwrap());
    assert!(store.mark_dkim_pending_visible(dom, "pub-k2", 100).unwrap());
    assert!(!store.mark_dkim_pending_visible(dom, "pub-k2", 200).unwrap(), "first sighting sticks");
    assert!(!store.promote_dkim_pending(dom, "pub-k2", 100 + Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS - 1).unwrap());
    let t = 100 + Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS;
    assert!(store.promote_dkim_pending(dom, "pub-k2", t).unwrap());
    let s = store.get_dkim_state(dom).unwrap().unwrap();
    assert_eq!(s.active.selector, Selector::Jk2);
    let r = s.retiring.as_ref().unwrap();
    assert_eq!((r.selector, r.public_spki_b64.as_str()), (Selector::Jk1, "pub-k1"));
    assert_eq!(s.published().len(), 2, "the old key keeps answering during the grace week");
    // Rotation stays refused while the old key retires.
    assert!(matches!(
        store.start_dkim_rotation("a", "a.example.com", key(Selector::Jk1, "k4")).unwrap(),
        MailDomainWrite::Busy
    ));
    assert_eq!(store.retire_expired_dkim(t + Store::DKIM_RETIRE_GRACE_SECS - 1).unwrap(), 0);
    assert_eq!(store.retire_expired_dkim(t + Store::DKIM_RETIRE_GRACE_SECS).unwrap(), 1);
    let s = store.get_dkim_state(dom).unwrap().unwrap();
    assert!(s.retiring.is_none());
    assert_eq!(s.published(), vec![(Selector::Jk2, "pub-k2")]);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn unbound_rows_are_unpublished_gcd_and_a_takeover_gets_a_fresh_dom_id() {
    let (store, path) = tmp_db();
    setup(&store, "a", "t1", "a.example.com");
    let md = added(store.add_mail_domain("a.example.com", "a", "t1", 1).unwrap());
    store.verify_mail_domain(&md, key(Selector::Jk1, "k1"), 2).unwrap();
    assert_eq!(store.list_publishable_mail_domains().unwrap().domains.len(), 1);

    // The custom domain leaves project a (released) and is claimed by tenant t2's project b.
    assert!(store.remove_domain("a.example.com").unwrap());
    assert!(!store.mail_domain_binding_valid(&md).unwrap());
    assert!(store.list_publishable_mail_domains().unwrap().domains.is_empty(), "unbound is never published");
    // Still listed (the API shows it as inactive) until GC or a takeover replaces it.
    assert_eq!(store.list_mail_domains("a").unwrap().len(), 1);
    setup(&store, "b", "t2", "a.example.com");
    // The new owner adds it before the GC ran: the stale row is replaced, keys and all.
    let md2 = added(store.add_mail_domain("a.example.com", "b", "t2", 3).unwrap());
    assert_ne!(md2.dom_id, md.dom_id);
    assert!(store.get_dkim_state(&md.dom_id).unwrap().is_none());
    assert_eq!(md2.status, MailDomainStatus::Pending);
    // The old project can't touch the new row.
    assert!(!store.remove_mail_domain("a", "a.example.com").unwrap());
    assert!(store.get_mail_domain("a.example.com").unwrap().is_some());

    // GC: drop b's custom domain; the row and its keys go.
    store.verify_mail_domain(&md2, key(Selector::Jk1, "k2"), 4).unwrap();
    store.remove_domain("a.example.com").unwrap();
    let gone = store.gc_mail_domains(0).unwrap();
    assert_eq!(gone.len(), 1);
    assert!(store.get_mail_domain("a.example.com").unwrap().is_none());
    assert!(store.get_dkim_state(&md2.dom_id).unwrap().is_none());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_recreated_project_slug_does_not_inherit_mail_state() {
    let (store, path) = tmp_db();
    setup(&store, "a", "t1", "a.example.com");
    let md = added(store.add_mail_domain("a.example.com", "a", "t1", 1).unwrap());
    store.verify_mail_domain(&md, key(Selector::Jk1, "k1"), 2).unwrap();
    let MailKeyCreate::Created(_, secret) = store.create_mail_key("a", "t1", "web").unwrap() else { panic!() };
    // The slug changes hands without teardown having run (the binding check is the backstop).
    store.delete_project("a").unwrap();
    assert_eq!(store.mail_key_sender(&secret).unwrap(), None, "no project");
    project(&store, "a", "t2");
    assert!(!store.mail_domain_binding_valid(&md).unwrap());
    assert_eq!(store.mail_key_sender(&secret).unwrap(), None, "the old owner's key");
    assert!(store.list_publishable_mail_domains().unwrap().domains.is_empty());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn teardown_removes_everything() {
    let (store, path) = tmp_db();
    setup(&store, "a", "t1", "a.example.com");
    setup(&store, "a", "t1", "b.example.com");
    for d in ["a.example.com", "b.example.com"] {
        let md = added(store.add_mail_domain(d, "a", "t1", 1).unwrap());
        store.verify_mail_domain(&md, key(Selector::Jk1, d), 2).unwrap();
    }
    assert!(matches!(store.create_mail_key("a", "t1", "web").unwrap(), MailKeyCreate::Created(..)));
    assert_eq!(store.delete_all_mail_domains("a").unwrap(), 2);
    assert_eq!(store.delete_all_mail_keys("a").unwrap(), 1);
    assert!(store.list_publishable_mail_domains().unwrap().domains.is_empty());
    assert!(store.list_mail_keys("a").unwrap().is_empty());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn mail_keys_are_tenant_bound_hashed_and_capped() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    project(&store, "b", "t2");
    assert!(matches!(store.create_mail_key("a", "t2", "x").unwrap(), MailKeyCreate::ProjectGone), "not t2's project");
    let MailKeyCreate::Created(k, secret) = store.create_mail_key("a", "t1", "web").unwrap() else { panic!() };
    assert!(secret.starts_with("jkmk_"));
    assert!(!k.token_fingerprint.contains(&secret[5..]), "only a fingerprint is stored");
    let found = store.lookup_mail_key_by_secret(&secret).unwrap().unwrap();
    assert_eq!((found.project_id.as_str(), found.tenant_id.as_str()), ("a", "t1"));
    assert!(store.lookup_mail_key_by_secret("jkmk_wrong").unwrap().is_none());
    // Live, but its project can't send (not approved): no admission (`mail_key_sender` tests).
    assert_eq!(store.mail_key_sender(&secret).unwrap(), None);
    // Another project can't revoke it.
    assert!(!store.delete_mail_key("b", &k.key_id).unwrap());
    assert!(store.delete_mail_key("a", &k.key_id).unwrap());
    assert!(store.lookup_mail_key_by_secret(&secret).unwrap().is_none());
    for i in 0..Store::MAX_MAIL_KEYS_PER_PROJECT {
        assert!(matches!(store.create_mail_key("a", "t1", &format!("k{i}")).unwrap(), MailKeyCreate::Created(..)));
    }
    assert!(matches!(store.create_mail_key("a", "t1", "over").unwrap(), MailKeyCreate::LimitReached));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn nothing_is_published_until_outbound_is_approved() {
    let (store, path) = tmp_db();
    project(&store, "a", "t1");
    store.approve_mail("a", "", 1).unwrap();
    assert!(store.claim_domain(&domain("a.example.com", "a", "t1", DomainStatus::Active)).unwrap());
    let md = added(store.add_mail_domain("a.example.com", "a", "t1", 1).unwrap());
    store.verify_mail_domain(&md, key(Selector::Jk1, "k1"), 2).unwrap();
    assert!(store.list_publishable_mail_domains().unwrap().domains.is_empty(), "verified but not approved");
    store.request_mail_outbound("a", "t1", "", 3).unwrap();
    assert!(store.list_publishable_mail_domains().unwrap().domains.is_empty(), "requested but not approved");
    store.approve_mail_outbound("a", 4).unwrap();
    assert_eq!(store.list_publishable_mail_domains().unwrap().domains.len(), 1);
    // Losing the approval (teardown) unpublishes at once.
    store.delete_mail_outbound("a").unwrap();
    assert!(store.list_publishable_mail_domains().unwrap().domains.is_empty());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn rows_a_newer_binary_wrote_are_neither_published_nor_collected() {
    let (store, path) = tmp_db();
    setup(&store, "a", "t1", "a.example.com");
    let md = added(store.add_mail_domain("a.example.com", "a", "t1", 1).unwrap());
    store.verify_mail_domain(&md, key(Selector::Jk1, "k1"), 2).unwrap();
    // A status this binary can't read (a rollback after a newer one wrote it).
    store.save_domain(&domain("a.example.com", "a", "t1", DomainStatus::Unknown)).unwrap();
    assert!(store.list_publishable_mail_domains().unwrap().domains.is_empty());
    assert!(store.gc_mail_domains(0).unwrap().is_empty());
    assert!(store.get_dkim_state(&md.dom_id).unwrap().is_some(), "keys survive the rollback");
    // Once it reads Active again, mail resumes under the same dom_id (no tenant DNS change).
    store.save_domain(&domain("a.example.com", "a", "t1", DomainStatus::Active)).unwrap();
    assert_eq!(store.list_publishable_mail_domains().unwrap().domains[0].domain.dom_id, md.dom_id);
    let _ = std::fs::remove_file(&path);
}

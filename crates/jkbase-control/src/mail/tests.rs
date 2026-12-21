//! Mail DNS model and reconciler: the guard, the diff, TXT chunking, keygen, and whole passes
//! against a fake provider and a fake resolver.

use super::dkim::*;
use super::dns::*;
use super::reconcile::*;
use crate::api::DnsLookup;
use crate::store::{DomainKind, DomainRecord, DomainStatus, MailDomainAdd, Project, ProjectState, Store};
use std::sync::{Arc, Mutex};

const DOM: &str = "dom-0123456789abcdef0123456789abcdef";

fn guard() -> MailDnsGuard {
    MailDnsGuard::new("m.jkbase.app").unwrap()
}

#[test]
fn guard_accepts_only_the_owned_shapes() {
    let g = guard();
    let ok = [
        format!("jk1.{DOM}.dkim.m.jkbase.app"),
        format!("JK2.{}.DKIM.M.JKBASE.APP.", DOM.to_uppercase()),
        format!("{DOM}.bounce.m.jkbase.app"),
        // jkbase's own (M2b): the unsubscribe MX and the confirm identity's DKIM and bounce.
        "unsub.m.jkbase.app".into(),
        "jk1._domainkey.unsub.m.jkbase.app".into(),
        "bounce.unsub.m.jkbase.app".into(),
    ];
    for n in &ok {
        assert!(g.classify(n).is_some(), "{n}");
    }
    let bad = [
        "jkbase.app".to_string(),
        "api.jkbase.app".into(),
        "m.jkbase.app".into(),
        "x.unsub.m.jkbase.app".into(),
        "unsub.m.jkbase.app.evil.com".into(),
        "jk3._domainkey.unsub.m.jkbase.app".into(),
        "x.bounce.unsub.m.jkbase.app".into(),
        "_domainkey.unsub.m.jkbase.app".into(),
        format!("jk1.{DOM}.dkim.evilm.jkbase.app"),
        format!("jk1.{DOM}.dkim.m.jkbase.app.evil.com"),
        format!("jk3.{DOM}.dkim.m.jkbase.app"),
        format!("x.jk1.{DOM}.dkim.m.jkbase.app"),
        "jk1.dom-0123.dkim.m.jkbase.app".to_string(),
        format!("{DOM}.dkim.m.jkbase.app"),
        format!("x.{DOM}.bounce.m.jkbase.app"),
        format!("{DOM}.bounce.m.jkhost.app"),
        "dom-0123456789ABCDEF0123456789abcdeg.bounce.m.jkbase.app".into(),
    ];
    for n in &bad {
        assert!(g.classify(n).is_none(), "{n}");
        assert!(g.check(n).is_err(), "{n}");
    }
    assert!(MailDnsGuard::new("jkbase.app").is_err(), "a bare zone apex is never a suffix");
    assert!(MailDnsGuard::new("m.jk base.app").is_err());
}

#[test]
fn txt_chunking_round_trips() {
    let long = "a".repeat(600);
    let wire = txt_wire_content(&long);
    assert_eq!(wire.matches('"').count(), 6, "600 bytes = 3 strings");
    assert_eq!(normalize_txt(&wire), long);
    assert_eq!(normalize_txt("\"ab\" \"cd\""), "abcd");
    assert_eq!(normalize_txt("plain"), "plain");
}

#[test]
fn dkim_keys_are_real_rsa_2048() {
    use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey};
    use rsa::traits::PublicKeyParts;
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    let k = generate_dkim_key(Selector::Jk1, 7).unwrap();
    let public = rsa::RsaPublicKey::from_public_key_der(&b64.decode(&k.public_spki_b64).unwrap()).unwrap();
    assert_eq!(public.size() * 8, DKIM_RSA_BITS);
    let private = rsa::RsaPrivateKey::from_pkcs8_der(&b64.decode(&k.private_pkcs8_b64).unwrap()).unwrap();
    assert_eq!(rsa::RsaPublicKey::from(&private), public);
    let txt = dkim_txt_value(&k.public_spki_b64);
    assert!(txt.starts_with("v=DKIM1; k=rsa; p=") && txt.len() > 255, "needs chunking");
}

fn existing(id: &str, name: &str, rtype: &str, content: &str) -> ExistingRecord {
    ExistingRecord {
        id: id.into(),
        name: name.into(),
        rtype: rtype.into(),
        content: content.into(),
        priority: None,
        ttl: MAIL_RECORD_TTL,
    }
}

#[test]
fn diff_ignores_foreign_names_and_dedups() {
    let g = guard();
    let desired = desired_records(&g, "ca-central-1", &[DomainDnsInput { dom_id: DOM, dkim: vec![(Selector::Jk1, "PUB")] }]);
    assert_eq!(desired.len(), 3);
    let bounce = g.bounce_name(DOM);
    let dkim = g.dkim_name(Selector::Jk1, DOM);
    let mut mx = existing("mx", &bounce, "MX", "feedback-smtp.ca-central-1.amazonses.com");
    mx.priority = Some(10);
    let have = vec![
        existing("plat", "api.jkbase.app", "A", "1.2.3.4"),
        existing("look", "x.evilm.jkbase.app", "TXT", "x"),
        mx,
        // SPF re-chunked differently by the provider: not churn.
        existing("spf", &bounce, "TXT", "\"v=spf1 include:\" \"amazonses.com -all\""),
        existing("dup", &bounce, "TXT", "\"stale\""),
        existing("cname", &dkim, "CNAME", "elsewhere.example.com"),
        existing("old", &g.dkim_name(Selector::Jk2, DOM), "TXT", "\"v=DKIM1; p=OLD\""),
    ];
    let ops = diff(&g, &have, &desired);
    let ids: Vec<String> = ops
        .iter()
        .map(|o| match o {
            DnsOp::Create(r) => format!("create {}", r.name),
            DnsOp::Update { id, .. } => format!("update {id}"),
            DnsOp::Delete { id, .. } => format!("delete {id}"),
        })
        .collect();
    assert!(!ids.iter().any(|s| s.contains("plat") || s.contains("look")), "{ids:?}");
    assert!(ids.contains(&"delete dup".to_string()), "{ids:?}");
    assert!(ids.contains(&"delete cname".to_string()), "{ids:?}");
    assert!(ids.contains(&"delete old".to_string()), "{ids:?}");
    assert!(ids.contains(&format!("create {dkim}")), "{ids:?}");
    assert_eq!(ids.len(), 4, "{ids:?}");
}

#[test]
fn budget_restores_before_it_deletes() {
    let rec = |i: usize| DnsRecord {
        name: format!("n{i}"),
        rtype: RecordType::Txt,
        content: String::new(),
        priority: None,
        ttl: 1,
    };
    let mut ops: Vec<DnsOp> = (0..120).map(|i| DnsOp::Delete { id: format!("d{i}"), name: format!("n{i}") }).collect();
    ops.extend((0..10).map(|i| DnsOp::Create(rec(i))));
    let (run, deferred) = budget(ops, MAX_DELETES_PER_PASS);
    assert_eq!(run.iter().filter(|o| matches!(o, DnsOp::Create(_))).count(), 10);
    assert_eq!(run.iter().filter(|o| matches!(o, DnsOp::Delete { .. })).count(), MAX_DELETES_PER_PASS);
    assert_eq!(deferred, 120 - MAX_DELETES_PER_PASS);
    let many: Vec<DnsOp> = (0..MAX_WRITES_PER_PASS + 5).map(|i| DnsOp::Create(rec(i))).collect();
    let (run, deferred) = budget(many, MAX_DELETES_PER_PASS);
    assert_eq!((run.len(), deferred), (MAX_WRITES_PER_PASS, 5));
}

/// A provider that, unlike the real contract, lists EVERY record, so the reconciler's own fence is
/// what's being tested. Records whatever was written.
#[derive(Default)]
struct FakeDns {
    records: Mutex<Vec<ExistingRecord>>,
    next: Mutex<u32>,
    /// Preflight fails while set (a provider outage or a bad credential).
    down: Mutex<bool>,
    /// Deletes made so far, and the one (1-based) that panics just after it is made.
    deleted: Mutex<usize>,
    panic_on_delete: Mutex<Option<usize>>,
}

impl FakeDns {
    fn add(&self, name: &str, rtype: &str, content: &str) -> String {
        let mut n = self.next.lock().unwrap();
        *n += 1;
        let id = format!("r{n}");
        self.records.lock().unwrap().push(existing(&id, name, rtype, content));
        id
    }
    fn at(&self, name: &str) -> Vec<ExistingRecord> {
        self.records.lock().unwrap().iter().filter(|r| r.name == name).cloned().collect()
    }
    fn len(&self) -> usize {
        self.records.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl DnsProvider for FakeDns {
    async fn list_records(&self) -> anyhow::Result<Vec<ExistingRecord>> {
        Ok(self.records.lock().unwrap().clone())
    }
    async fn create_record(&self, r: &DnsRecord) -> anyhow::Result<()> {
        let id = self.add(&r.name, r.rtype.as_str(), &r.content);
        let mut recs = self.records.lock().unwrap();
        let e = recs.iter_mut().find(|e| e.id == id).unwrap();
        (e.priority, e.ttl) = (r.priority, r.ttl);
        Ok(())
    }
    async fn update_record(&self, id: &str, r: &DnsRecord) -> anyhow::Result<()> {
        let mut recs = self.records.lock().unwrap();
        let e = recs.iter_mut().find(|e| e.id == id).ok_or_else(|| anyhow::anyhow!("no {id}"))?;
        *e = ExistingRecord {
            id: id.into(),
            name: r.name.clone(),
            rtype: r.rtype.as_str().into(),
            content: r.content.clone(),
            priority: r.priority,
            ttl: r.ttl,
        };
        Ok(())
    }
    async fn delete_record(&self, id: &str) -> anyhow::Result<()> {
        self.records.lock().unwrap().retain(|e| e.id != id);
        let n = {
            let mut d = self.deleted.lock().unwrap();
            *d += 1;
            *d
        };
        if *self.panic_on_delete.lock().unwrap() == Some(n) {
            panic!("injected panic after delete {n}");
        }
        Ok(())
    }
    async fn preflight(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!*self.down.lock().unwrap(), "provider down");
        Ok(())
    }
}

/// A resolver that answers TXT from the fake provider's records once `public` is true (i.e. the
/// records have propagated).
fn lookup(dns: Arc<FakeDns>, public: Arc<Mutex<bool>>) -> DnsLookup {
    Arc::new(move |name: String, rtype: &'static str| {
        let (dns, public) = (dns.clone(), public.clone());
        Box::pin(async move {
            if rtype != "TXT" || !*public.lock().unwrap() {
                return Ok(vec![]);
            }
            Ok(dns.at(&name).into_iter().filter(|r| r.rtype == "TXT").map(|r| r.content).collect())
        })
    })
}

fn tmp_store() -> (Store, std::path::PathBuf) {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let path = std::env::temp_dir().join(format!("jkbase-mail-test-{nanos}.redb"));
    (Store::open(&path).unwrap(), path)
}

fn key(selector: Selector, tag: &str) -> DkimKey {
    DkimKey {
        selector,
        private_pkcs8_b64: format!("priv-{tag}"),
        public_spki_b64: format!("PUB{tag}"),
        created_unix: 1,
    }
}

/// A verified mail domain `host` on project `p`; returns its dom_id.
fn verified(store: &Store, p: &str, host: &str) -> String {
    if store.get_project(p).unwrap().is_none() {
        store
            .create_project(&Project {
                id: p.into(),
                name: p.into(),
                tenant_id: Some("t1".into()),
                current_version: None,
                state: ProjectState::Stopped,
                vm_ip: None,
                domains: vec![],
                generation: None,
                offsite_backup: false,
            })
            .unwrap();
        // D11 and MB2: records are published only for a project approved for mail and outbound.
        store.approve_mail(p, "", 1).unwrap();
        store.request_mail_outbound(p, "t1", "", 1).unwrap();
        store.approve_mail_outbound(p, 1).unwrap();
    }
    assert!(store
        .claim_domain(&DomainRecord {
            host: host.into(),
            project_id: p.into(),
            tenant_id: "t1".into(),
            site: None,
            kind: DomainKind::Custom,
            status: DomainStatus::Active,
            token: String::new(),
            created_at: 0,
            acme_delegation: None,
        })
        .unwrap());
    let MailDomainAdd::Added(md) = store.add_mail_domain(host, p, "t1", 1).unwrap() else {
        panic!("not added")
    };
    store.verify_mail_domain(&md, key(Selector::Jk1, "k1"), 2).unwrap();
    md.dom_id
}

#[tokio::test]
async fn passes_publish_heal_rotate_and_unpublish() {
    let (store, path) = tmp_store();
    let settings = MailSettings::new("m.jkbase.app", "ca-central-1").unwrap();
    let g = settings.guard.clone();
    let dns = Arc::new(FakeDns::default());
    let public = Arc::new(Mutex::new(false));
    let lookup = lookup(dns.clone(), public.clone());
    let plat = dns.add("api.jkbase.app", "A", "1.2.3.4");
    let look = dns.add("x.evilm.jkbase.app", "TXT", "\"v=DKIM1\"");
    let pass = |now| {
        let (store, dns, lookup, settings) = (store.clone(), dns.clone(), lookup.clone(), settings.clone());
        async move { run_pass(&store, Some(dns.as_ref() as &dyn DnsProvider), &lookup, &settings, now, MAX_DELETES_PER_PASS).await.unwrap() }
    };

    // Unverified domains publish nothing; jkbase's own confirm identity (M2b) is published once,
    // whatever the projects: its DKIM key, and its bounce MX and SPF.
    let r = pass(10).await;
    assert_eq!((r.created, r.updated, r.deleted, r.failed), (3, 0, 0, 0));
    assert!(!dns.at(&g.platform_dkim_name(Selector::Jk1)).is_empty());
    assert_eq!(pass(10).await, PassReport::default());

    let dom = verified(&store, "a", "a.example.com");
    let r = pass(10).await;
    assert_eq!((r.created, r.updated, r.deleted, r.failed), (3, 0, 0, 0));
    let jk1 = g.dkim_name(Selector::Jk1, &dom);
    assert_eq!(normalize_txt(&dns.at(&jk1)[0].content), dkim_txt_value("PUBk1"));
    assert_eq!(pass(11).await, PassReport::default(), "converged");

    // Hand edits are reverted: a deleted record comes back, an edited one is rewritten, an extra goes.
    let id = dns.at(&jk1)[0].id.clone();
    dns.records.lock().unwrap().retain(|e| e.id != id);
    let bounce = g.bounce_name(&dom);
    let spf = dns.at(&bounce).into_iter().find(|e| e.rtype == "TXT").unwrap().id;
    dns.records.lock().unwrap().iter_mut().find(|e| e.id == spf).unwrap().content = "\"v=spf1 +all\"".into();
    dns.add(&bounce, "TXT", "\"injected\"");
    let r = pass(12).await;
    assert_eq!((r.created, r.updated, r.deleted), (1, 1, 1));
    assert_eq!(pass(13).await, PassReport::default());

    // Rotation: jk2 is published but not credited until the resolver returns it.
    assert!(matches!(
        store.start_dkim_rotation("a", "a.example.com", key(Selector::Jk2, "k2")).unwrap(),
        crate::store::MailDomainWrite::Done
    ));
    let r = pass(100).await;
    assert_eq!((r.created, r.marked_visible), (1, 0));
    *public.lock().unwrap() = true;
    assert_eq!(pass(200).await.marked_visible, 1);
    assert_eq!(pass(200 + Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS - 1).await.promoted, 0);
    let t = 200 + Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS;
    assert_eq!(pass(t).await.promoted, 1);
    assert_eq!(store.get_dkim_state(&dom).unwrap().unwrap().active.selector, Selector::Jk2);
    assert_eq!(dns.at(&jk1).len(), 1, "the old key still answers during the grace week");
    let r = pass(t + Store::DKIM_RETIRE_GRACE_SECS).await;
    assert_eq!((r.retired_keys, r.deleted), (1, 1));
    assert!(dns.at(&jk1).is_empty());

    // Removal unpublishes, within the caller's delete allowance; the platform's and look-alike
    // records are never touched.
    store.remove_mail_domain("a", "a.example.com").unwrap();
    let r = run_pass(&store, Some(dns.as_ref() as &dyn DnsProvider), &lookup, &settings, t + Store::DKIM_RETIRE_GRACE_SECS, 0)
        .await
        .unwrap();
    assert_eq!((r.deleted, r.deferred), (0, 3), "no allowance left: deletes wait");
    let r = pass(t + Store::DKIM_RETIRE_GRACE_SECS + 1).await;
    assert_eq!(r.deleted, 3);
    let left: Vec<String> = dns.records.lock().unwrap().iter().map(|e| e.id.clone()).collect();
    // What stays: the platform's own record, the look-alike, and jkbase's confirm identity.
    assert_eq!(left[..2], [plat, look]);
    assert_eq!(dns.len(), 5);
    assert_eq!(dns.at(&g.platform_dkim_name(Selector::Jk1)).len(), 1);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn without_a_provider_passes_still_gc() {
    let (store, path) = tmp_store();
    let settings = MailSettings::new("m.jkbase.app", "ca-central-1").unwrap();
    let lookup = lookup(Arc::new(FakeDns::default()), Arc::new(Mutex::new(false)));
    verified(&store, "a", "a.example.com");
    store.remove_domain("a.example.com").unwrap();
    let r = run_pass(&store, None, &lookup, &settings, 5, MAX_DELETES_PER_PASS).await.unwrap();
    assert_eq!(r.gc_domains, 1);
    assert!(store.get_mail_domain("a.example.com").unwrap().is_none());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn settings_reject_bad_regions() {
    assert!(MailSettings::new("m.jkbase.app", "ca-central-1").is_ok());
    for bad in ["", "CA", "a/b", "x.amazonaws.com"] {
        assert!(MailSettings::new("m.jkbase.app", bad).is_err(), "{bad}");
    }
}

/// A provider that's down when the loop starts publishes nothing (and the loop keeps running: GC
/// still happens), then publishes once its preflight passes on a retry.
#[tokio::test]
async fn the_loop_waits_out_a_provider_outage() {
    let (store, path) = tmp_store();
    let settings = MailSettings::new("m.jkbase.app", "ca-central-1").unwrap();
    let dns = Arc::new(FakeDns::default());
    *dns.down.lock().unwrap() = true;
    let lookup = lookup(dns.clone(), Arc::new(Mutex::new(false)));
    verified(&store, "a", "a.example.com");
    let provider: Arc<dyn DnsProvider> = dns.clone();
    let task = tokio::spawn(reconcile_loop(store.clone(), Some(provider), lookup, settings.clone()));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(dns.len(), 0, "nothing is written before the preflight passes");
    assert!(!task.is_finished(), "a provider outage never ends the loop");
    *dns.down.lock().unwrap() = false;
    // The retry comes after the backoff; a paused clock gets there without waiting 30 s.
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(31)).await;
    tokio::time::resume();
    for _ in 0..50 {
        if dns.len() == 6 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(dns.len(), 6, "published once the provider is back (3 platform, 3 domain)");
    task.abort();
    let _ = std::fs::remove_file(&path);
}

#[test]
fn deletes_are_budgeted_per_window_not_per_pass() {
    let t0 = tokio::time::Instant::now();
    let mut w = DeleteWindow::new(t0);
    assert_eq!(w.allowance(t0), MAX_DELETES_PER_PASS);
    w.record(30);
    // Kicked passes seconds apart share what's left.
    assert_eq!(w.allowance(t0 + std::time::Duration::from_secs(2)), MAX_DELETES_PER_PASS - 30);
    w.record(MAX_DELETES_PER_PASS - 30);
    assert_eq!(w.allowance(t0 + std::time::Duration::from_secs(4)), 0);
    // A new window starts after the sweep interval.
    assert_eq!(w.allowance(t0 + std::time::Duration::from_secs(601)), MAX_DELETES_PER_PASS);
}

/// An unreadable mail row is skipped, not fatal, but it might own records that now look unwanted:
/// the pass still publishes, and deletes nothing until the row is readable again.
#[tokio::test]
async fn an_unreadable_row_holds_deletes_but_not_the_pass() {
    let (store, path) = tmp_store();
    let settings = MailSettings::new("m.jkbase.app", "ca-central-1").unwrap();
    let dns = Arc::new(FakeDns::default());
    let lookup = lookup(dns.clone(), Arc::new(Mutex::new(false)));
    let p = Some(dns.as_ref() as &dyn DnsProvider);
    verified(&store, "a", "a.example.com");
    run_pass(&store, p, &lookup, &settings, 10, MAX_DELETES_PER_PASS).await.unwrap();
    let published = dns.len();
    crate::store::test_support::put_raw_mail_rows(&store, "bad.example.com", "dom-bad", b"\xff");
    store.remove_mail_domain("a", "a.example.com").unwrap();
    verified(&store, "a", "b.example.com");
    let r = run_pass(&store, p, &lookup, &settings, 11, MAX_DELETES_PER_PASS).await.unwrap();
    assert_eq!((r.created, r.deleted, r.deferred, r.unreadable), (3, 0, 3, 1));
    assert_eq!(dns.len(), published + 3);
    let _ = std::fs::remove_file(&path);
}

/// M1 review: tenant API calls kicked a full zone listing every 2 s. However hard tenants kick,
/// kicked passes now come at most once per KICK_MIN_INTERVAL, and a kick is still honoured.
#[tokio::test(start_paused = true)]
async fn kicked_passes_are_paced() {
    use std::time::Duration;
    let kick = Arc::new(tokio::sync::Notify::new());
    let k = kick.clone();
    tokio::spawn(async move {
        loop {
            k.notify_one();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let t0 = tokio::time::Instant::now();
    let window = Duration::from_secs(300);
    let mut passes = 0u32;
    while t0.elapsed() < window {
        passes += 1;
        until_next_pass(&kick, tokio::time::Instant::now(), SWEEP_EVERY).await;
    }
    let paced = (window.as_secs() / KICK_MIN_INTERVAL.as_secs()) as u32;
    assert_eq!(passes, paced, "one kicked pass per interval, not one per debounce");
    // A lone kick long after the last pass runs after the debounce only.
    let last = tokio::time::Instant::now() - Duration::from_secs(600);
    let kicked = tokio::time::Instant::now();
    assert_eq!(kicked_pass_at(last, kicked), kicked + Duration::from_secs(2));
}

/// PR #172 review: the supervisor restarts a panicked loop. The delete window must outlive the
/// run, deletes made before the panic included, or each restart would open a fresh budget.
#[tokio::test]
async fn a_restarted_loop_keeps_its_delete_window() {
    let (store, path) = tmp_store();
    let settings = MailSettings::new("m.jkbase.app", "ca-central-1").unwrap();
    let dns = Arc::new(FakeDns::default());
    for i in 0..MAX_DELETES_PER_PASS * 2 {
        dns.add(&format!("jk1.dom-{i:032x}.dkim.m.jkbase.app"), "TXT", "\"v=DKIM1\"");
    }
    *dns.panic_on_delete.lock().unwrap() = Some(30);
    let lookup = lookup(dns.clone(), Arc::new(Mutex::new(false)));
    let provider: Arc<dyn DnsProvider> = dns.clone();
    let run = || tokio::spawn(reconcile_loop(store.clone(), Some(provider.clone()), lookup.clone(), settings.clone()));
    assert!(run().await.unwrap_err().is_panic());
    let restarted = run();
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(*dns.deleted.lock().unwrap(), MAX_DELETES_PER_PASS, "30 before the panic, 20 after");
    restarted.abort();
    let _ = std::fs::remove_file(&path);
}

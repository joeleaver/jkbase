//! The provisioning pass against a recording provider: create, converge idempotently, pause,
//! rotate (provider first, then promotion), resume after a failed step, take over, tear down.

use super::dkim::{DkimKey, Selector};
use super::provision::*;
use crate::store::{
    DomainKind, DomainRecord, DomainStatus, MailDomainAdd, OutboundWrite, PlatformMailIdentity,
    Project, ProjectState, Store,
};
use jkbase_common::mail_edge::Stream;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct Recorder {
    calls: Mutex<Vec<String>>,
    /// Calls whose name starts with this fail.
    pub(super) fail: Mutex<Option<String>>,
    /// The next call whose name starts with this finds its resource gone ([`ProviderGone`]).
    pub(super) gone: Mutex<Option<String>>,
    /// The provider has verified no identity.
    pub(super) unverified: std::sync::atomic::AtomicBool,
}

impl Recorder {
    pub(super) fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
    fn call(&self, c: String) -> anyhow::Result<()> {
        if let Some(f) = self.fail.lock().unwrap().as_deref()
            && c.starts_with(f)
        {
            anyhow::bail!("injected");
        }
        let mut gone = self.gone.lock().unwrap();
        if gone.as_deref().is_some_and(|g| c.starts_with(g)) {
            *gone = None;
            return Err(anyhow::Error::new(ProviderGone).context(c));
        }
        drop(gone);
        self.calls.lock().unwrap().push(c);
        Ok(())
    }
}

#[async_trait::async_trait]
impl MailProvider for Recorder {
    async fn ensure_tenant(&self, t: &str) -> anyhow::Result<()> {
        self.call(format!("ensure_tenant {t}"))
    }
    async fn delete_tenant(&self, t: &str) -> anyhow::Result<()> {
        self.call(format!("delete_tenant {t}"))
    }
    async fn ensure_identity(&self, d: &str, k: &DkimKey) -> anyhow::Result<()> {
        self.call(format!("ensure_identity {d} {}", k.public_spki_b64))
    }
    async fn set_signing_key(&self, d: &str, k: &DkimKey) -> anyhow::Result<()> {
        self.call(format!("set_signing_key {d} {}", k.public_spki_b64))
    }
    async fn associate(&self, t: &str, d: &str) -> anyhow::Result<()> {
        self.call(format!("associate {t} {d}"))
    }
    async fn dissociate(&self, t: &str, d: &str) -> anyhow::Result<()> {
        self.call(format!("dissociate {t} {d}"))
    }
    async fn delete_identity(&self, d: &str) -> anyhow::Result<()> {
        self.call(format!("delete_identity {d}"))
    }
    async fn set_paused(&self, t: &str, p: bool) -> anyhow::Result<()> {
        self.call(format!("set_paused {t} {p}"))
    }
    async fn identity_verified(&self, d: &str) -> anyhow::Result<bool> {
        self.call(format!("identity_verified {d}"))?;
        Ok(!self.unverified.load(std::sync::atomic::Ordering::SeqCst))
    }
}

pub(super) fn key(selector: Selector, tag: &str) -> DkimKey {
    DkimKey {
        selector,
        private_pkcs8_b64: format!("priv-{tag}"),
        public_spki_b64: format!("pub-{tag}"),
        created_unix: 1,
    }
}

pub(super) fn tmp() -> (Store, std::path::PathBuf) {
    // A counter too: two tests starting in the same nanosecond (seen under a loaded CI box) would
    // otherwise share a file and fail on its lock.
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "jkbase-provision-test-{}-{nanos}-{n}.redb",
        std::process::id()
    ));
    (Store::open(&path).unwrap(), path)
}

/// Project `p` of `t`, approved, with `host` verified. Returns the mail domain's dom_id.
pub(super) fn approved(store: &Store, p: &str, t: &str, host: &str) -> String {
    if store.get_project(p).unwrap().is_none() {
        store
            .create_project(&Project {
                id: p.into(),
                name: p.into(),
                tenant_id: Some(t.into()),
                current_version: None,
                state: ProjectState::Stopped,
                vm_ip: None,
                domains: vec![],
                generation: None,
            })
            .unwrap();
        store.approve_mail(p, "", 1).unwrap();
        store.request_mail_outbound(p, t, "", 1).unwrap();
        assert_eq!(
            store.approve_mail_outbound(p, 1).unwrap(),
            OutboundWrite::Done
        );
    }
    assert!(
        store
            .claim_domain(&DomainRecord {
                host: host.into(),
                project_id: p.into(),
                tenant_id: t.into(),
                site: None,
                kind: DomainKind::Custom,
                status: DomainStatus::Active,
                token: String::new(),
                created_at: 0,
                acme_delegation: None,
            })
            .unwrap()
    );
    let MailDomainAdd::Added(md) = store.add_mail_domain(host, p, t, 1).unwrap() else {
        panic!()
    };
    store
        .verify_mail_domain(&md, key(Selector::Jk1, host), 1)
        .unwrap();
    md.dom_id
}

fn tenant(store: &Store, p: &str) -> String {
    stream_tenant(store, p, Stream::Transactional)
}

/// The project's marketing tenant (`prj-…-mk`, M2b): provisioned beside the transactional one.
fn mk_tenant(store: &Store, p: &str) -> String {
    stream_tenant(store, p, Stream::Marketing)
}

fn stream_tenant(store: &Store, p: &str, s: Stream) -> String {
    store
        .get_mail_outbound(p)
        .unwrap()
        .unwrap()
        .provider_tenant(s)
}

#[tokio::test]
async fn approval_provisions_once_and_converges() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    approved(&store, "a", "t1", "a.example.com");
    let t = tenant(&store, "a");
    let m = mk_tenant(&store, "a");
    provision_pass(&store, &rec, false, 10).await.unwrap();
    assert_eq!(
        rec.take(),
        vec![
            format!("ensure_tenant {t}"),
            format!("ensure_tenant {m}"),
            "ensure_identity a.example.com pub-a.example.com".to_string(),
            format!("associate {t} a.example.com"),
            format!("associate {m} a.example.com"),
            format!("set_paused {t} false"),
            format!("set_paused {m} false"),
        ]
    );
    let row = store
        .get_mail_provisioned(&store.get_mail_outbound("a").unwrap().unwrap().mail_id)
        .unwrap()
        .unwrap();
    assert_eq!(row.streams, vec![Stream::Transactional, Stream::Marketing]);
    assert!(row.identities.contains_key("a.example.com"));
    // Nothing changed: nothing called.
    let r = provision_pass(&store, &rec, false, 11).await.unwrap();
    assert_eq!(r, ProvisionReport::default());
    assert!(rec.take().is_empty());
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn an_unapproved_project_gets_nothing() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    approved(&store, "a", "t1", "a.example.com");
    store.delete_mail_outbound("a").unwrap();
    store.request_mail_outbound("a", "t1", "", 2).unwrap();
    provision_pass(&store, &rec, false, 10).await.unwrap();
    assert!(rec.take().is_empty());
    assert!(store.list_mail_provisioned().unwrap().is_empty());
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn pauses_reach_the_provider() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    approved(&store, "a", "t1", "a.example.com");
    let t = tenant(&store, "a");
    provision_pass(&store, &rec, false, 10).await.unwrap();
    rec.take();
    store
        .pause_mail_outbound("a", Some(Stream::Transactional), "", 11)
        .unwrap();
    provision_pass(&store, &rec, false, 12).await.unwrap();
    assert_eq!(rec.take(), vec![format!("set_paused {t} true")]);
    store.unpause_mail_outbound("a", None, 13).unwrap();
    store.set_global_mail_pause(true, "", 13).unwrap();
    provision_pass(&store, &rec, false, 14).await.unwrap();
    // The transactional tenant stays paused (by the global switch now); the marketing one,
    // untouched by the stream pause, is paused by it too.
    let m = mk_tenant(&store, "a");
    assert_eq!(rec.take(), vec![format!("set_paused {m} true")]);
    // Lifted here, and the provider doesn't answer: whether it takes mail is unknown until it does.
    store.set_global_mail_pause(false, "", 15).unwrap();
    *rec.fail.lock().unwrap() = Some("set_paused".into());
    provision_pass(&store, &rec, false, 15).await.unwrap();
    let row = || store.list_mail_provisioned().unwrap().pop().unwrap();
    assert!(!row().takes(Stream::Transactional) && !row().takes(Stream::Marketing));
    *rec.fail.lock().unwrap() = None;
    provision_pass(&store, &rec, false, 16).await.unwrap();
    assert!(row().takes(Stream::Transactional) && row().takes(Stream::Marketing));
    // When the provider took it, not when it was asked for; the identity is as old as it was.
    assert_eq!(row().changed[&Stream::Transactional], 16);
    provision_pass(&store, &rec, false, 17).await.unwrap();
    assert_eq!(row().changed[&Stream::Transactional], 16);
    assert_eq!(row().identities["a.example.com"].changed_unix, Some(10));
    assert_eq!(
        rec.take(),
        vec![
            format!("set_paused {t} false"),
            format!("set_paused {m} false")
        ]
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn a_failed_step_resumes_where_it_stopped() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    approved(&store, "a", "t1", "a.example.com");
    let t = tenant(&store, "a");
    *rec.fail.lock().unwrap() = Some("associate".into());
    let r = provision_pass(&store, &rec, false, 10).await.unwrap();
    assert_eq!(r.failed, 1);
    let row = store.list_mail_provisioned().unwrap().pop().unwrap();
    assert!(
        row.identities.is_empty(),
        "an identity not associated isn't recorded, so the gate refuses it"
    );
    *rec.fail.lock().unwrap() = None;
    rec.take();
    let m = mk_tenant(&store, "a");
    provision_pass(&store, &rec, false, 11).await.unwrap();
    assert_eq!(
        rec.take(),
        vec![
            "ensure_identity a.example.com pub-a.example.com".to_string(),
            format!("associate {t} a.example.com"),
            format!("associate {m} a.example.com"),
        ]
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn rotation_switches_the_provider_before_promotion() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    let dom = approved(&store, "a", "t1", "a.example.com");
    provision_pass(&store, &rec, false, 10).await.unwrap();
    rec.take();
    store
        .start_dkim_rotation("a", "a.example.com", key(Selector::Jk2, "k2"))
        .unwrap();
    assert!(
        store
            .mark_dkim_pending_visible(&dom, "pub-k2", 100)
            .unwrap()
    );
    // Visible but not yet a negative-cache TTL: the provider keeps the active key.
    provision_pass(
        &store,
        &rec,
        false,
        100 + Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS - 1,
    )
    .await
    .unwrap();
    assert!(rec.take().is_empty());
    assert_eq!(
        store.provider_signing_key(&dom).unwrap().as_deref(),
        Some("pub-a.example.com")
    );
    let ready = 100 + Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS;
    provision_pass(&store, &rec, false, ready).await.unwrap();
    assert_eq!(
        rec.take(),
        vec!["set_signing_key a.example.com pub-k2".to_string()]
    );
    assert_eq!(
        store.provider_signing_key(&dom).unwrap().as_deref(),
        Some("pub-k2")
    );
    // After promotion the active key is the one already signing: no further call.
    assert!(store.promote_dkim_pending(&dom, "pub-k2", ready).unwrap());
    provision_pass(&store, &rec, false, ready + 1)
        .await
        .unwrap();
    assert!(rec.take().is_empty());
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn teardown_removes_everything_but_a_domain_someone_else_now_holds() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    approved(&store, "a", "t1", "a.example.com");
    approved(&store, "a", "t1", "shared.example.com");
    let ta = tenant(&store, "a");
    let ma = mk_tenant(&store, "a");
    provision_pass(&store, &rec, false, 10).await.unwrap();
    // shared.example.com moves to tenant t2's approved project b.
    assert!(store.remove_domain("shared.example.com").unwrap());
    store.gc_mail_domains(0).unwrap();
    approved(&store, "b", "t2", "shared.example.com");
    let tb = tenant(&store, "b");
    rec.take();
    provision_pass(&store, &rec, false, 11).await.unwrap();
    let calls = rec.take();
    assert!(calls.contains(&format!("dissociate {ta} shared.example.com")));
    assert!(calls.contains(&format!("associate {tb} shared.example.com")));
    assert!(
        !calls
            .iter()
            .any(|c| c == "delete_identity shared.example.com"),
        "b still sends from it: {calls:?}"
    );
    // a's approval goes: its tenant and its own identity are deleted, b's survives.
    store.delete_mail_outbound("a").unwrap();
    provision_pass(&store, &rec, false, 12).await.unwrap();
    let calls = rec.take();
    assert_eq!(
        calls,
        vec![
            format!("dissociate {ta} a.example.com"),
            format!("dissociate {ma} a.example.com"),
            "delete_identity a.example.com".to_string(),
            format!("delete_tenant {ta}"),
            format!("delete_tenant {ma}"),
        ]
    );
    assert_eq!(store.list_mail_provisioned().unwrap().len(), 1);
    let _ = std::fs::remove_file(&path);
}

/// PR #172 review: an unreadable row may be the live domain another project holds, and `wanted`
/// can't see it. A project losing approval then lets go of its identities but deletes none.
#[tokio::test]
async fn teardown_deletes_no_identity_while_a_row_is_unreadable() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    approved(&store, "a", "t1", "shared.example.com");
    let (ta, ma) = (tenant(&store, "a"), mk_tenant(&store, "a"));
    provision_pass(&store, &rec, false, 10).await.unwrap();
    // shared.example.com moves to t2's project b, whose row then can't be read, as a loses approval.
    assert!(store.remove_domain("shared.example.com").unwrap());
    store.gc_mail_domains(0).unwrap();
    let b_dom = approved(&store, "b", "t2", "shared.example.com");
    crate::store::test_support::put_raw_mail_rows(&store, "shared.example.com", &b_dom, b"\xff");
    store.delete_mail_outbound("a").unwrap();
    rec.take();
    provision_pass(&store, &rec, false, 11).await.unwrap();
    let calls = rec.take();
    assert!(
        !calls.iter().any(|c| c.starts_with("delete_identity")),
        "b may still send from it: {calls:?}"
    );
    assert!(calls.contains(&format!("dissociate {ta} shared.example.com")));
    assert!(calls.contains(&format!("dissociate {ma} shared.example.com")));
    let rows = store.list_mail_provisioned().unwrap();
    assert!(
        rows.iter()
            .any(|r| r.identities.contains_key("shared.example.com")),
        "a's row stays to finish the teardown once every row reads"
    );
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn the_confirm_identity_is_registered_once_and_joins_only_marketing_tenants() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    store
        .put_platform_mail_identity_if_absent(PlatformMailIdentity {
            domain: "unsub.m.jkbase.app".into(),
            key: key(Selector::Jk1, "unsub"),
            provider_ready: false,
            notices_ready: false,
        })
        .unwrap();
    approved(&store, "a", "t1", "a.example.com");
    let (t, m) = (tenant(&store, "a"), mk_tenant(&store, "a"));
    provision_pass(&store, &rec, false, 10).await.unwrap();
    let calls = rec.take();
    assert_eq!(
        calls[0], "ensure_identity unsub.m.jkbase.app pub-unsub",
        "{calls:?}"
    );
    assert!(calls.contains(&format!("associate {m} unsub.m.jkbase.app")));
    assert!(!calls.contains(&format!("associate {t} unsub.m.jkbase.app")));
    assert!(
        store
            .get_platform_mail_identity()
            .unwrap()
            .unwrap()
            .provider_ready
    );
    let row = store.list_mail_provisioned().unwrap().pop().unwrap();
    assert_eq!(row.confirm_identity.as_deref(), Some("unsub.m.jkbase.app"));
    // Converged: neither the identity nor the association is redone.
    provision_pass(&store, &rec, false, 11).await.unwrap();
    assert!(rec.take().is_empty());
    // Teardown never deletes jkbase's own identity.
    store.delete_mail_outbound("a").unwrap();
    provision_pass(&store, &rec, false, 12).await.unwrap();
    let calls = rec.take();
    assert!(
        !calls.iter().any(|c| c.contains("delete_identity unsub.")),
        "{calls:?}"
    );
    assert!(store.get_platform_mail_identity().unwrap().is_some());
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn an_m2_row_gains_its_marketing_tenant_without_holding_up_the_rest() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    approved(&store, "a", "t1", "a.example.com");
    let (t, m) = (tenant(&store, "a"), mk_tenant(&store, "a"));
    provision_pass(&store, &rec, false, 10).await.unwrap();
    rec.take();
    // The row as M2 left it: the transactional tenant and its identity, no marketing stream.
    let mut row = store.list_mail_provisioned().unwrap().pop().unwrap();
    row.streams = vec![Stream::Transactional];
    row.provider_paused.remove(&Stream::Marketing);
    row.confirm_identity = None;
    store.put_mail_provisioned(&row).unwrap();

    // Associating the old identity with the new tenant fails: that stream waits for the next
    // pass, and the row's other work (here a pause) still reaches the provider.
    *rec.fail.lock().unwrap() = Some(format!("associate {m}"));
    store
        .pause_mail_outbound("a", Some(Stream::Transactional), "", 11)
        .unwrap();
    let r = provision_pass(&store, &rec, false, 11).await.unwrap();
    assert_eq!(r.failed, 1, "{r:?}");
    let calls = rec.take();
    assert!(calls.contains(&format!("ensure_tenant {m}")), "{calls:?}");
    assert!(calls.contains(&format!("set_paused {t} true")), "{calls:?}");
    let row = store.list_mail_provisioned().unwrap().pop().unwrap();
    assert_eq!(row.streams, vec![Stream::Transactional]);

    // Next pass: every existing identity joins the marketing tenant before it counts as there.
    *rec.fail.lock().unwrap() = None;
    let r = provision_pass(&store, &rec, false, 12).await.unwrap();
    assert_eq!(r.failed, 0, "{r:?}");
    let calls = rec.take();
    assert!(
        calls.contains(&format!("associate {m} a.example.com")),
        "{calls:?}"
    );
    let row = store.list_mail_provisioned().unwrap().pop().unwrap();
    assert_eq!(row.streams, vec![Stream::Transactional, Stream::Marketing]);
    let _ = std::fs::remove_file(&path);
}

/// M1 review: a NotFound on the key switch or the pause retried forever against the identity or
/// tenant we'd recorded. Gone means the record goes and the resource is created afresh.
#[tokio::test]
async fn a_resource_gone_at_the_provider_is_re_created() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    let dom = approved(&store, "a", "t1", "a.example.com");
    let (t, m) = (tenant(&store, "a"), mk_tenant(&store, "a"));
    provision_pass(&store, &rec, false, 10).await.unwrap();
    rec.take();

    // The identity vanished: the switch to jk2 finds nothing, so it is re-created with jk2 and
    // re-joined to both tenants, in the same pass.
    store
        .start_dkim_rotation("a", "a.example.com", key(Selector::Jk2, "k2"))
        .unwrap();
    store
        .mark_dkim_pending_visible(&dom, "pub-k2", 100)
        .unwrap();
    *rec.gone.lock().unwrap() = Some("set_signing_key".into());
    let ready = 100 + Store::DKIM_PROMOTE_AFTER_VISIBLE_SECS;
    let r = provision_pass(&store, &rec, false, ready).await.unwrap();
    assert_eq!((r.failed, r.identities_created), (1, 1));
    assert_eq!(
        rec.take(),
        vec![
            "ensure_identity a.example.com pub-k2".to_string(),
            format!("associate {t} a.example.com"),
            format!("associate {m} a.example.com"),
        ]
    );
    assert_eq!(
        store.provider_signing_key(&dom).unwrap().as_deref(),
        Some("pub-k2")
    );

    // The marketing tenant vanished: its pause finds nothing, so the stream is forgotten and the
    // next pass re-creates the tenant, re-joins the identity, then pauses it.
    store
        .pause_mail_outbound("a", Some(Stream::Marketing), "x", ready)
        .unwrap();
    *rec.gone.lock().unwrap() = Some(format!("set_paused {m}"));
    let r = provision_pass(&store, &rec, false, ready + 1)
        .await
        .unwrap();
    assert_eq!(r.failed, 1);
    let row = store.list_mail_provisioned().unwrap().pop().unwrap();
    assert_eq!(row.streams, vec![Stream::Transactional]);
    rec.take();
    provision_pass(&store, &rec, false, ready + 2)
        .await
        .unwrap();
    let calls = rec.take();
    assert!(calls.contains(&format!("ensure_tenant {m}")), "{calls:?}");
    assert!(
        calls.contains(&format!("associate {m} a.example.com")),
        "{calls:?}"
    );
    assert!(calls.contains(&format!("set_paused {m} true")), "{calls:?}");
    assert!(
        provision_pass(&store, &rec, false, ready + 3)
            .await
            .unwrap()
            == ProvisionReport::default()
    );
    let _ = std::fs::remove_file(&path);
}

/// The provider holds the line too: only people's mail may name the platform's own domain, so an
/// app stream's tenant never has it, however the stream and the domain come together.
#[tokio::test]
async fn the_platforms_own_domain_joins_no_app_stream() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    approved(&store, "a", "t1", "a.example.com");
    let needs = path.with_extension("needs");
    let granted = store.grant_platform_mail_domain("jkbase.app", "a", &needs, 1);
    let crate::store::PlatformMailGrant::Granted(md) = granted.unwrap() else {
        panic!()
    };
    store
        .verify_mail_domain(&md, key(Selector::Jk1, "apex"), 1)
        .unwrap();
    let joined = |calls: Vec<String>| {
        let apex = calls.into_iter().filter(|c| c.contains("jkbase.app"));
        apex.collect::<Vec<_>>()
    };
    provision_pass(&store, &rec, false, 10).await.unwrap();
    assert_eq!(joined(rec.take()), ["ensure_identity jkbase.app pub-apex"]);
    // A stream that comes later joins the identities already there: not this one.
    let id = store.get_mail_outbound("a").unwrap().unwrap().mail_id;
    let mut row = store.get_mail_provisioned(&id).unwrap().unwrap();
    assert!(row.identities.contains_key("jkbase.app"));
    row.streams.retain(|s| *s != Stream::Marketing);
    store.put_mail_provisioned(&row).unwrap();
    provision_pass(&store, &rec, false, 11).await.unwrap();
    let calls = rec.take();
    assert!(calls.contains(&format!(
        "associate {} a.example.com",
        mk_tenant(&store, "a")
    )));
    assert_eq!(joined(calls), Vec::<String>::new());
    std::fs::remove_file(&needs).unwrap();
    std::fs::remove_file(&path).unwrap();
}

#[tokio::test]
async fn notices_get_their_own_tenant_once_the_identity_is_there() {
    let (store, path) = tmp();
    let rec = Recorder::default();
    let put = |provider_ready| PlatformMailIdentity {
        domain: "unsub.m.jkbase.app".into(),
        key: key(Selector::Jk1, "unsub"),
        provider_ready,
        notices_ready: false,
    };
    let prepare = || super::mailbox_notices::prepare_tenant(&store, &rec);
    prepare().await.unwrap();
    store
        .put_platform_mail_identity_if_absent(put(false))
        .unwrap();
    prepare().await.unwrap();
    assert!(rec.take().is_empty(), "nothing to join yet");
    let ready = |s: &Store| s.get_platform_mail_identity().unwrap().unwrap();
    let spki = ready(&store).key.public_spki_b64;
    store.mark_platform_mail_identity_ready(&spki).unwrap();
    prepare().await.unwrap();
    let calls = rec.take();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls.iter().all(|c| c.contains("prj-platform")));
    assert!(ready(&store).notices_ready);
    prepare().await.unwrap();
    assert!(rec.take().is_empty(), "once");
    let _ = std::fs::remove_file(&path);
}

/// The edge's three calls, as it makes them; there is nothing for it here.
#[tokio::test]
async fn the_edge_can_ask_for_notices() {
    use tower::ServiceExt;
    let (store, path) = tmp();
    let kick = std::sync::Arc::new(tokio::sync::Notify::new());
    let st = std::sync::Arc::new(super::edge::EdgeState::new(store, "m.jkbase.app", kick));
    for (path, body, want) in [
        ("/v1/notice/lease", r#"{"max":20}"#, 200),
        (
            "/v1/notice/submitted",
            r#"{"notice_id":"ntc-x","provider_message_id":"p"}"#,
            409,
        ),
        (
            "/v1/notice/failed",
            r#"{"notice_id":"ntc-x","permanent":false}"#,
            409,
        ),
    ] {
        let req = axum::http::Request::post(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let app = super::edge::edge_router(st.clone());
        let got = app.oneshot(req).await.unwrap().status();
        assert_eq!(got.as_u16(), want, "{path}");
    }
    let _ = std::fs::remove_file(&path);
}

use super::*;
use crate::tls::cert_files::certified_key_from_pem;
use crate::tls::health::{TokenBucket, load_health};
use crate::tls::{DnsProvider, TlsConfig, unix_now};
use async_trait::async_trait;
use base64::Engine;
use rcgen::{CertificateParams, KeyPair};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Mutex, RwLock};

/// A zone that answers as told and counts what is asked of it.
#[derive(Default)]
pub(in crate::tls) struct Zone {
    pub(in crate::tls) has_address: Mutex<Option<bool>>,
    /// Those that have none, whatever `has_address` says.
    pub(in crate::tls) has_not: Mutex<Vec<String>>,
    pub(in crate::tls) asked: Mutex<Vec<String>>,
}

#[async_trait]
impl DnsProvider for Zone {
    async fn create_txt(&self, _: &str, _: &str) -> Result<String> {
        unreachable!("the CA below never gets as far as a challenge")
    }
    async fn delete_txt(&self, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn has_address_record(&self, name: &str) -> Result<bool> {
        self.asked.lock().unwrap().push(name.into());
        let has = self.has_address.lock().unwrap().context("no answer")?;
        Ok(has && !self.has_not.lock().unwrap().iter().any(|n| n == name))
    }
}

/// A CA that takes connections, counts them and says nothing: one = an order was started.
pub(in crate::tls) async fn silent_ca() -> (String, Arc<AtomicUsize>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}/", l.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let n = calls.clone();
    tokio::spawn(async move {
        while l.accept().await.is_ok() {
            n.fetch_add(1, Ordering::SeqCst);
        }
    });
    (url, calls)
}

pub(in crate::tls) async fn manager(dir: &Path, zone: Arc<Zone>, ca: &str) -> Arc<CertManager> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let credentials = serde_json::from_value(serde_json::json!({
        "id": format!("{ca}account"),
        "key_pkcs8": b64.encode(KeyPair::generate().unwrap().serialize_der()),
        "urls": {"newNonce": ca, "newAccount": ca, "newOrder": ca},
    }))
    .unwrap();
    let account = instant_acme::Account::builder().unwrap();
    let account = account.from_credentials(credentials).await.unwrap();
    Arc::new(CertManager {
        cfg: TlsConfig {
            domain: "example.test".into(),
            cert_dir: dir.to_path_buf(),
            dns_provider: zone,
            acme_email: "ops@example.test".into(),
            acme_directory: None,
            acme_ca_root: None,
            acme_delegation_zone: "_acme-delegation.example.test".into(),
            dns_lookup: Arc::new(|_, _| Box::pin(async { Ok(Vec::new()) })),
            order_gate: None,
            tenant_orders_per_3h: 1,
            tenant_renewal_reserve_percent: 0,
        },
        domains: Default::default(),
        account,
        resolver: Arc::new(Resolver {
            platform_domain: "example.test".into(),
            wildcard: RwLock::new(Some(cert("*.example.test").2)),
            db_wildcard: RwLock::new(Some(cert("*.db.example.test").2)),
            mail_wildcard: RwLock::new(None),
            files_wildcard: RwLock::new(None),
            signed_wildcard: RwLock::new(None),
            hosts: RwLock::new(HashMap::new()),
        }),
        challenges: Default::default(),
        health: Mutex::new(load_health(&dir.join("health.json"))),
        health_dirty: AtomicBool::new(false),
        health_flush: Default::default(),
        tenant_bucket: Mutex::new(TokenBucket::per_3h(1, 0, unix_now())),
        mx_enabled: AtomicBool::new(false),
        mail_enabled: AtomicBool::new(false),
        mail_names: Default::default(),
        files_enabled: AtomicBool::new(false),
        signed_enabled: AtomicBool::new(false),
    })
}

pub(in crate::tls) fn cert(name: &str) -> (String, String, Arc<CertifiedKey>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let key = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec![name.to_string()]).unwrap();
    let (cert, key) = (params.self_signed(&key).unwrap().pem(), key.serialize_pem());
    let ck = certified_key_from_pem(cert.as_bytes(), key.as_bytes()).unwrap();
    (cert, key, Arc::new(ck))
}

/// The page at `mail.` would lose its address: no order unless the zone surely holds one.
#[tokio::test]
async fn no_order_unless_the_mail_page_has_its_own_address() {
    for (answer, orders) in [(None, false), (Some(false), false), (Some(true), true)] {
        let dir = tempfile::tempdir().unwrap();
        let zone = Arc::new(Zone::default());
        *zone.has_address.lock().unwrap() = answer;
        let (ca, calls) = silent_ca().await;
        let m = manager(dir.path(), zone.clone(), &ca).await;
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(5), m.ensure_mail_wildcard()).await;
        assert_eq!(*zone.asked.lock().unwrap(), ["mail.example.test"]);
        assert_eq!(calls.load(Ordering::SeqCst) > 0, orders, "{answer:?}");
        assert!(m.resolver.mail_wildcard.read().unwrap().is_none());
    }
}

#[tokio::test]
async fn a_backend_that_cant_list_gets_no_certificate() {
    struct NoList;
    #[async_trait]
    impl DnsProvider for NoList {
        async fn create_txt(&self, _: &str, _: &str) -> Result<String> {
            unreachable!()
        }
        async fn delete_txt(&self, _: &str) -> Result<()> {
            unreachable!()
        }
    }
    assert!(
        NoList
            .has_address_record("mail.example.test")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn nothing_is_due_until_the_ports_are_on_and_a_cached_cert_is_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let zone = Arc::new(Zone::default());
    let (ca, calls) = silent_ca().await;
    let m = manager(dir.path(), zone.clone(), &ca).await;
    assert!(!m.mail_cert_due(), "off: reconcile must leave it alone");

    let (chain, key, _) = cert("*.mail.example.test");
    std::fs::write(dir.path().join("mail-fullchain.pem"), chain).unwrap();
    std::fs::write(dir.path().join("mail-privkey.pem"), key).unwrap();
    m.enable_mail_cert();
    for _ in 0..500 {
        if m.resolver.mail_wildcard.read().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(m.resolver.mail_wildcard.read().unwrap().is_some());
    assert!(!m.mail_cert_due(), "fresh");
    std::fs::remove_file(dir.path().join("mail-fullchain.pem")).unwrap();
    assert!(m.mail_cert_due(), "on and missing");
    // A fresh cached cert needs neither the zone nor the CA.
    assert!(zone.asked.lock().unwrap().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_mail_ports_show_the_mail_certificate_or_none() {
    let dir = tempfile::tempdir().unwrap();
    let m = manager(dir.path(), Arc::default(), "https://127.0.0.1:1/").await;
    let only = MailOnly {
        all: m.resolver.clone(),
        names: m.mail_names(),
    };
    assert!(
        only.select("mbx-0a.mail.example.test").is_none(),
        "not issued"
    );
    let mail = cert("*.mail.example.test").2;
    *m.resolver.mail_wildcard.write().unwrap() = Some(mail.clone());
    let got = only.select("MBX-0a.mail.example.test.").unwrap();
    assert!(Arc::ptr_eq(&got, &mail));
    for other in [
        "mail.example.test",
        "shop.example.test",
        "shop.db.example.test",
        "evil.test",
    ] {
        assert!(only.select(other).is_none(), "{other}");
    }

    // A readable name: its own certificate, never a wildcard over it, and only while it is listed.
    let (web, own) = (cert("*.a.test").2, cert("mail.a.test").2);
    let show = |host: &str, c: &Arc<CertifiedKey>| {
        let mut hosts = m.resolver.hosts.write().unwrap();
        hosts.insert(host.into(), c.clone());
    };
    show("*.a.test", &web);
    m.mail_names().add("mail.a.test");
    assert!(only.select("mail.a.test").is_none(), "none of its own yet");
    show("mail.a.test", &own);
    assert!(Arc::ptr_eq(&only.select("mail.a.test").unwrap(), &own));
    m.mail_names().remove("mail.a.test");
    assert!(only.select("mail.a.test").is_none());

    // The platform's two have its wildcard.
    let apex = cert("*.example.test").2;
    *m.resolver.wildcard.write().unwrap() = Some(apex.clone());
    for name in ["imap.example.test", "smtp.example.test"] {
        assert!(Arc::ptr_eq(&only.select(name).unwrap(), &apex));
    }
}

#[tokio::test]
async fn a_mail_name_is_ordered_for_only_while_dns_leads_here() {
    use jkbase_common::mail_names::Points;
    let dir = tempfile::tempdir().unwrap();
    let zone: Arc<Zone> = Arc::default();
    let (ca, calls) = silent_ca().await;
    let m = manager(dir.path(), zone.clone(), &ca).await;
    let names = m.mail_names();
    names.add("mail.a.test");
    for points in [Points::Unasked, Points::Nowhere, Points::Elsewhere] {
        names.note("mail.a.test", points);
        m.ensure_cert("mail.a.test").await;
        // Not even its CAA is looked up.
        assert!(zone.asked.lock().unwrap().is_empty(), "{points:?}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

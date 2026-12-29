use super::*;
use crate::tls::mail::tests::{Zone, cert, manager, silent_ca};
use crate::tls::resolver::{Resolver, WildcardKind, classify_wildcard};
use std::time::Duration;

fn slot(r: &Resolver, label: &str) -> bool {
    match label {
        FILES_LABEL => r.files_wildcard.read().unwrap().is_some(),
        _ => r.signed_wildcard.read().unwrap().is_some(),
    }
}

/// The names below `files.` would lose their address: no order unless the zone surely has both.
#[tokio::test]
async fn no_order_unless_the_zone_has_both_address_records() {
    for (answer, asked, orders) in [
        (None, 1, false),
        (Some(false), 1, false),
        (Some(true), 2, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let zone = Arc::new(Zone::default());
        *zone.has_address.lock().unwrap() = answer;
        let (ca, calls) = silent_ca().await;
        let m = manager(dir.path(), zone.clone(), &ca).await;
        let order = m.ensure_file_wildcard(FILES_LABEL);
        let _ = tokio::time::timeout(Duration::from_secs(5), order).await;
        let names = ["files.example.test", "*.files.example.test"];
        assert_eq!(*zone.asked.lock().unwrap(), names[..asked]);
        assert_eq!(calls.load(Ordering::SeqCst) > 0, orders, "{answer:?}");
        assert!(!slot(&m.resolver, FILES_LABEL));
    }
}

#[tokio::test]
async fn each_is_due_only_once_its_own_address_is_on() {
    let dir = tempfile::tempdir().unwrap();
    let zone = Arc::new(Zone::default());
    let (ca, calls) = silent_ca().await;
    let m = manager(dir.path(), zone.clone(), &ca).await;
    assert!(!m.file_cert_due(FILES_LABEL) && !m.file_cert_due(SIGNED_LABEL));
    m.renew_file_certs();

    let (chain, key, _) = cert("*.files.example.test");
    std::fs::write(dir.path().join("files-fullchain.pem"), chain).unwrap();
    std::fs::write(dir.path().join("files-privkey.pem"), key).unwrap();
    m.enable_files_cert();
    for _ in 0..500 {
        if slot(&m.resolver, FILES_LABEL) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(slot(&m.resolver, FILES_LABEL), "the cached one is loaded");
    assert!(!m.file_cert_due(FILES_LABEL), "fresh");
    std::fs::remove_file(dir.path().join("files-fullchain.pem")).unwrap();
    assert!(m.file_cert_due(FILES_LABEL), "on and missing");
    assert!(!m.file_cert_due(SIGNED_LABEL), "off");
    assert!(!slot(&m.resolver, SIGNED_LABEL));
    // Neither the zone nor the CA was asked for either.
    assert!(zone.asked.lock().unwrap().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

/// A CA that never answers: the renewal pass goes on at once, and doesn't order twice.
#[tokio::test]
async fn an_order_that_hangs_holds_nothing_up() {
    let dir = tempfile::tempdir().unwrap();
    let zone = Arc::new(Zone::default());
    *zone.has_address.lock().unwrap() = Some(true);
    let (ca, calls) = silent_ca().await;
    let m = manager(dir.path(), zone, &ca).await;
    m.enable_files_cert();
    m.renew_file_certs(); // returns at once: it isn't async
    for _ in 0..500 {
        if calls.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    m.renew_file_certs();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one order in flight");
    assert_eq!(
        classify_wildcard("a.files.example.test", "example.test"),
        WildcardKind::Files
    );
    assert!(m.resolver.wildcard.read().unwrap().is_some());
}

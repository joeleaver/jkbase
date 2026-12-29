//! Projects whose VM sleeps.

use super::*;

#[tokio::test]
async fn a_sleeping_static_site_is_served_without_a_wake() {
    let s = setup("still", EdgeMode::Compare, &[PROJECT], false).await;
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "vm");

    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "edge");
    assert!(send(s.proxy_port, "GET", "/none.js").await.0.contains("404"));
    assert!(s.edge.meter().drain()[PROJECT].1 > 4, "counted");
    assert_eq!(s.wakes.load(Ordering::SeqCst), 0);

    // Over its bandwidth cap the wake gate answers, which refuses it.
    s.edge.set_over_quota(PROJECT, true);
    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "vm");
    assert_eq!(s.wakes.load(Ordering::SeqCst), 1);
}

/// Deleted, waiting for a redeploy, or between two versions: no entry in the version table.
#[tokio::test]
async fn a_sleeping_project_that_serves_no_version_goes_to_the_wake_gate() {
    let s = setup("gone", EdgeMode::Serve, &[], false).await;
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.served.sync::<()>(PROJECT, || Ok(None)).unwrap();
    s.vm.answer("/", "text/html; charset=utf-8", "vm");
    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "vm");
    assert_eq!(s.wakes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_sleeping_site_at_its_limit_is_woken() {
    let limits = ReadLimitsConfig {
        bodies_per_project: 0,
        ..ReadLimitsConfig::default()
    };
    let s = setup_limited("full", EdgeMode::Serve, &[], false, limits).await;
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "vm");
    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "vm");
    assert_eq!(s.wakes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_page_wakes_the_app_behind_it_and_a_file_does_not() {
    let s = setup("app", EdgeMode::Serve, &[], false).await;
    let t = tree(&s.hosting, 1);
    std::fs::write(t.join("index.html"), "edge").unwrap();
    std::fs::write(t.join("a.css"), "css").unwrap();
    std::fs::write(
        t.join("_routes.json"),
        r#"{"/api":{"service":"server","name":"web"}}"#,
    )
    .unwrap();
    serve_entry(&s.served, 1);

    assert_eq!(send(s.proxy_port, "GET", "/a.css").await.2, "css");
    assert!(send(s.proxy_port, "GET", "/none.js").await.0.contains("404"));
    send(s.proxy_port, "HEAD", "/").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.wakes.load(Ordering::SeqCst), 0);

    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "edge");
    let woken = async {
        while s.wakes.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(Duration::from_secs(5), woken).await.expect("woken");
    assert_eq!(s.vm.hits.load(Ordering::SeqCst), 0);
}

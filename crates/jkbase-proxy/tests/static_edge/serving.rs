//! Answers from the tree, and the switch.

use super::*;

#[tokio::test]
async fn serve_mode_answers_from_the_tree_and_meters_it_once() {
    let s = setup("serve", EdgeMode::Compare, &[PROJECT], true).await;
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "from the edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "from the vm");

    let (status, head, body) = send(s.proxy_port, "GET", "/").await;
    assert!(status.contains("200"), "{status}");
    assert_eq!(body, "from the edge");
    assert!(
        head.to_ascii_lowercase().contains("content-length: 13"),
        "{head}"
    );
    assert_eq!(s.vm.hits.load(Ordering::SeqCst), 0, "the VM never saw it");
    let metered = s.edge.meter().drain();
    let (rx, tx) = metered[PROJECT];
    assert!(rx > 0, "request bytes are counted");
    assert!(tx > 13 && tx < 13 + 400, "body and head, once: {tx}");
    assert!(s.edge.meter().drain().is_empty());

    // HEAD: the length, no body, still not the VM.
    let (_, head, body) = send(s.proxy_port, "HEAD", "/").await;
    assert!(
        head.to_ascii_lowercase().contains("content-length: 13"),
        "{head}"
    );
    assert!(body.is_empty());
    assert_eq!(s.vm.hits.load(Ordering::SeqCst), 0);

    // What the edge declines still reaches the VM.
    let (_, _, body) = send(s.proxy_port, "POST", "/").await;
    assert_eq!(body, "from the vm");
    assert_eq!(s.vm.hits.load(Ordering::SeqCst), 1);
    assert_eq!(s.edge.stats().snapshot().served, 2);
}

#[tokio::test]
async fn the_switch_takes_hold_at_the_next_request() {
    let s = setup("switch", EdgeMode::Compare, &[], true).await;
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "vm");
    let mut settings = SwitchSettings::default();
    settings.projects.insert(PROJECT.into(), Answers::Edge);
    for (stopped, from) in [(false, "edge"), (true, "vm"), (false, "edge")] {
        settings.stopped = stopped;
        s.switch.sync(|| Ok::<_, ()>(settings.clone())).unwrap();
        assert_eq!(send(s.proxy_port, "GET", "/").await.2, from);
    }
}

#[tokio::test]
async fn a_deployments_tables_are_read_once() {
    let s = setup("tables", EdgeMode::Serve, &[], true).await;
    let t = tree(&s.hosting, 1);
    std::fs::write(t.join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "vm");
    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "edge");

    // A table the edge would refuse, if it read it again.
    std::fs::write(t.join("_routes.json"), "not json").unwrap();
    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "edge");

    // Another deployment's are its own: refused, so the VM answers, the second time from memory.
    std::fs::write(tree(&s.hosting, 2).join("_routes.json"), "not json").unwrap();
    serve_entry(&s.served, 2);
    for n in 1..=2 {
        assert_eq!(send(s.proxy_port, "GET", "/").await.2, "vm");
        assert_eq!(s.edge.stats().snapshot().declined.tables, n);
    }
}

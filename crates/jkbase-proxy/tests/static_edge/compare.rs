//! Compare mode: the visitor gets the VM's answer, and every difference is counted.

use super::*;

#[tokio::test]
async fn compare_counts_a_match_and_leaves_the_answer_alone() {
    let s = setup("match", EdgeMode::Compare, &[], true).await;
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "hello").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "hello");

    let (status, head, body) = send(s.proxy_port, "GET", "/").await;
    assert!(status.contains("200"), "{status}");
    assert_eq!(body, "hello");
    assert!(
        head.contains("vm-etag"),
        "the visitor got the VM's own answer: {head}"
    );
    let st = stats_reach(&s.edge, |st| st.matched == 1).await;
    assert_eq!((st.sampled, st.mismatched), (1, 0));
    assert!(
        s.edge.meter().drain().is_empty(),
        "compare mode serves, and meters, nothing"
    );
}

#[tokio::test]
async fn a_version_that_disagrees_raises_the_mismatch_count() {
    let s = setup("mismatch", EdgeMode::Compare, &[], true).await;
    // The table serves v1; the VM answers as if it ran v2.
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "one").unwrap();
    std::fs::write(tree(&s.hosting, 2).join("index.html"), "two").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "two");

    let (_, _, body) = send(s.proxy_port, "GET", "/").await;
    assert_eq!(
        body, "two",
        "compare mode never changes what the visitor gets"
    );
    stats_reach(&s.edge, |st| st.mismatched == 1).await;
    send(s.proxy_port, "GET", "/").await;
    stats_reach(&s.edge, |st| st.mismatched == 2).await;

    // A header difference counts too.
    s.vm.answer("/", "text/plain", "one");
    send(s.proxy_port, "GET", "/").await;
    let st = stats_reach(&s.edge, |st| st.mismatched == 3).await;
    assert_eq!(st.matched, 0);
}

/// A visitor resuming a file it holds sends a validator AND a range. The VM's validator matches,
/// which wins over the range: a 304 for the whole file, not a difference from a 206.
#[tokio::test]
async fn a_vm_304_to_a_request_with_a_range_is_a_match() {
    let s = setup("range304", EdgeMode::Compare, &[], true).await;
    std::fs::write(tree(&s.hosting, 1).join("a.jpg"), "0123456789").unwrap();
    serve_entry(&s.served, 1);
    let vm = |status: &str, more: &str, body: &str| {
        let raw = format!(
            "HTTP/1.1 {status}\r\nContent-Type: image/jpeg\r\nCache-Control: \
             public, max-age=3600\r\nAccept-Ranges: bytes\r\nETag: \"vm-etag\"\r\n{more}\
             Connection: close\r\n\r\n{body}"
        );
        (s.vm.answers.lock().unwrap()).insert("/a.jpg".to_string(), raw);
    };
    let headers = "If-None-Match: \"vm-etag\"\r\nRange: bytes=0-3\r\n";

    vm("304 Not Modified", "", "");
    let (status, _, _) = send_with(s.proxy_port, "GET", "/a.jpg", headers).await;
    assert!(status.contains("304"), "{status}");
    let st = stats_reach(&s.edge, |st| st.matched + st.mismatched == 1).await;
    assert_eq!(st.mismatched, 0);

    // A validator that didn't match leaves the range in force, and the 206s are compared.
    let partial = "Content-Range: bytes 0-3/10\r\nContent-Length: 4\r\n";
    vm("206 Partial Content", partial, "0123");
    send_with(s.proxy_port, "GET", "/a.jpg", headers).await;
    let st = stats_reach(&s.edge, |st| st.matched + st.mismatched == 2).await;
    assert_eq!(st.mismatched, 0);
    vm("206 Partial Content", partial, "9999");
    send_with(s.proxy_port, "GET", "/a.jpg", headers).await;
    stats_reach(&s.edge, |st| st.mismatched == 1).await;
}

/// The app's own requests are told apart from static ones the edge couldn't answer, in both
/// modes.
#[tokio::test]
async fn an_app_route_is_counted_as_the_apps() {
    for serve in [&[][..], &[PROJECT][..]] {
        let s = setup("approute", EdgeMode::Compare, serve, true).await;
        let routes = r#"{"/api":{"service":"server","name":"web"}}"#;
        std::fs::write(tree(&s.hosting, 1).join("_routes.json"), routes).unwrap();
        serve_entry(&s.served, 1);
        s.vm.answer("/api/x", "application/json", "{}");
        let (_, _, body) = send(s.proxy_port, "GET", "/api/x").await;
        assert_eq!(body, "{}");
        let st = stats_reach(&s.edge, |st| st.declined.total() == 1).await;
        assert_eq!(st.declined.server, 1, "{st:?}");
    }
}

#[tokio::test]
async fn a_missing_version_is_declined_not_compared() {
    let s = setup("missing", EdgeMode::Compare, &[], true).await;
    serve_entry(&s.served, 5); // no v5 tree on disk
    s.vm.answer("/", "text/html; charset=utf-8", "vm");
    let (_, _, body) = send(s.proxy_port, "GET", "/").await;
    assert_eq!(body, "vm");
    let st = stats_reach(&s.edge, |st| st.declined.no_tree == 1).await;
    assert_eq!(st.declined.total(), 1);
    assert_eq!((st.matched, st.mismatched), (0, 0));

    // No entry at all: not even sampled.
    s.served.sync::<()>(PROJECT, || Ok(None)).unwrap();
    send(s.proxy_port, "GET", "/").await;
    assert_eq!(s.edge.stats().snapshot().sampled, 1);
}

#[tokio::test]
async fn off_does_nothing_and_a_sleeping_project_is_never_compared() {
    let s = setup("off", EdgeMode::Off, &[PROJECT], true).await;
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "vm");
    let (_, _, body) = send(s.proxy_port, "GET", "/").await;
    assert_eq!(body, "vm", "off overrides the serve list");
    assert!(s.edge.stats().snapshot().is_zero());

    let s = setup("asleep", EdgeMode::Compare, &[], false).await;
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "vm");
    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "vm");
    assert_eq!(s.wakes.load(Ordering::SeqCst), 1);
    assert!(s.edge.stats().snapshot().is_zero());
}

#[tokio::test]
async fn a_body_past_the_hash_cap_is_counted_incomplete_and_sent_whole() {
    let s = setup("big", EdgeMode::Compare, &[], true).await;
    let big = "x".repeat(17 * 1024 * 1024);
    std::fs::write(tree(&s.hosting, 1).join("big.txt"), &big).unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/big.txt", "text/plain; charset=utf-8", &big);

    let (_, _, body) = send(s.proxy_port, "GET", "/big.txt").await;
    assert_eq!(body.len(), big.len(), "the visitor gets every byte");
    let st = stats_reach(&s.edge, |st| st.incomplete == 1).await;
    assert_eq!((st.matched, st.mismatched), (0, 0));
}

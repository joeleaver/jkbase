//! What one project or visitor can't take from the others.

use super::*;

/// A lookup that can't have its turn (here: there are none) doesn't hold the visitor up.
#[tokio::test]
async fn a_lookup_that_waits_too_long_goes_to_the_vm() {
    let limits = ReadLimitsConfig {
        reads_per_project: 0,
        ..ReadLimitsConfig::default()
    };
    let s = setup_limited("wait", EdgeMode::Serve, &[], true, limits).await;
    std::fs::write(tree(&s.hosting, 1).join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "vm");
    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "vm");
    assert_eq!(s.edge.stats().snapshot().limited, 1);
}

#[tokio::test]
async fn a_body_keeps_its_permit_until_the_visitor_goes() {
    let limits = ReadLimitsConfig {
        bodies_per_project: 1,
        ..ReadLimitsConfig::default()
    };
    let s = setup_limited("permit", EdgeMode::Serve, &[], true, limits).await;
    let t = tree(&s.hosting, 1);
    // Far more than the socket buffers hold, so a visitor that stops reading keeps it open.
    std::fs::write(t.join("big.bin"), vec![7u8; 64 * 1024 * 1024]).unwrap();
    std::fs::write(t.join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "vm");

    let mut slow = connect(s.proxy_port).await;
    slow.write_all(
        format!("GET /big.bin HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut first = [0u8; 64];
    timeout(Duration::from_secs(5), slow.read_exact(&mut first))
        .await
        .expect("the download started")
        .unwrap();
    assert!(first.starts_with(b"HTTP/1.1 200"));

    // The download is still being sent: the project's one body permit is held, so the next
    // request goes to the VM, which is always a correct answer.
    let (_, _, body) = send(s.proxy_port, "GET", "/").await;
    assert_eq!(body, "vm");
    assert_eq!(s.edge.stats().snapshot().limited, 1);

    // The visitor goes: the permit comes back with the body, and the edge answers again.
    drop(slow);
    let mut served = false;
    for _ in 0..100 {
        let (_, _, body) = send(s.proxy_port, "GET", "/").await;
        if body == "edge" {
            served = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(served, "the permit was never released");
}

/// Start downloading `path` and read its first bytes only.
async fn start(port: u16, path: &str) -> TcpStream {
    let mut sock = connect(port).await;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut first = [0u8; 64];
    timeout(Duration::from_secs(5), sock.read_exact(&mut first))
        .await
        .expect("the download started")
        .unwrap();
    assert!(first.starts_with(b"HTTP/1.1 200"));
    sock
}

#[tokio::test]
async fn a_visitor_that_stops_reading_is_cut_off_and_a_slow_one_is_not() {
    let limits = ReadLimitsConfig {
        visitor_window: Duration::from_millis(400),
        visitor_min_bytes: 1024,
        ..ReadLimitsConfig::default()
    };
    let s = setup_limited("stall", EdgeMode::Serve, &[], true, limits).await;
    let len = 32 * 1024 * 1024;
    std::fs::write(tree(&s.hosting, 1).join("big.bin"), vec![7u8; len]).unwrap();
    serve_entry(&s.served, 1);

    let _stopped = start(s.proxy_port, "/big.bin").await;
    let mut slow = start(s.proxy_port, "/big.bin").await;
    let mut buf = vec![0u8; 1 << 20];
    let mut got = 0;
    // Over many windows, though the kernel takes several of them at once.
    let whole = async {
        loop {
            match slow.read(&mut buf).await.expect("not cut off") {
                0 => break,
                n => got += n,
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(Duration::from_secs(60), whole).await.unwrap();
    assert!(got > len, "all of it, and the end of the head");
    let st = stats_reach(&s.edge, |st| st.too_slow > 0).await;
    assert_eq!((st.served, st.too_slow), (2, 1));
}

#[tokio::test]
async fn a_project_over_its_bandwidth_gets_nothing_more_from_the_edge() {
    let s = setup("quota", EdgeMode::Serve, &[], true).await;
    let t = tree(&s.hosting, 1);
    let len = 64 * 1024 * 1024;
    std::fs::write(t.join("big.bin"), vec![7u8; len]).unwrap();
    std::fs::write(t.join("index.html"), "edge").unwrap();
    serve_entry(&s.served, 1);
    s.vm.answer("/", "text/html; charset=utf-8", "vm");

    let mut download = start(s.proxy_port, "/big.bin").await;
    s.edge.set_over_quota(PROJECT, true);
    let mut rest = Vec::new();
    let end = download.read_to_end(&mut rest);
    let _ = timeout(Duration::from_secs(30), end)
        .await
        .expect("it ends");
    assert!(rest.len() < len, "cut short");
    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "vm");

    s.edge.set_over_quota(PROJECT, false);
    assert_eq!(send(s.proxy_port, "GET", "/").await.2, "edge");
}

/// A deploy lets a download of the old version finish; a delete doesn't.
#[tokio::test]
async fn a_download_ends_with_its_project() {
    let s = setup("deleted", EdgeMode::Serve, &[], true).await;
    let t = tree(&s.hosting, 1);
    let len = 64 * 1024 * 1024;
    std::fs::write(t.join("big.bin"), vec![7u8; len]).unwrap();
    serve_entry(&s.served, 1);

    let mut finishes = start(s.proxy_port, "/big.bin").await;
    s.served.sync::<()>(PROJECT, || Ok(None)).unwrap();
    let mut rest = Vec::new();
    let end = timeout(Duration::from_secs(30), finishes.read_to_end(&mut rest));
    end.await.expect("it ends").unwrap();
    assert!(rest.len() >= len, "all of it");

    serve_entry(&s.served, 1);
    let mut cut = start(s.proxy_port, "/big.bin").await;
    s.served.sync::<()>(PROJECT, || Ok(None)).unwrap();
    s.served.end(PROJECT);
    let mut rest = Vec::new();
    let end = timeout(Duration::from_secs(30), cut.read_to_end(&mut rest));
    let _ = end.await.expect("it ends");
    assert!(rest.len() < len, "cut short");
}

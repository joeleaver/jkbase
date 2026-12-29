//! `mail.{domain}` reaches the jkbase-mail edge's loopback listener (design §4(a)): a ~15 MiB raw
//! send streams through uncapped (the edge enforces its own limit), client identity headers are
//! re-stamped rather than passed, and with no edge configured the host is never a tenant's.

use std::time::Duration;

use jkbase_proxy::{DomainTarget, ProxyConfig, new_domain_map, new_routing_table, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const BODY: usize = 15 * 1024 * 1024;

/// Reads one request (headers + `Content-Length` body) and answers
/// `len=<bytes read>;path=<path>;xff=<x-forwarded-for>;tag=<who>`.
async fn spawn_backend(tag: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut seen = Vec::new();
                let mut buf = vec![0u8; 64 * 1024];
                let end = loop {
                    if let Some(i) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                };
                let head = String::from_utf8_lossy(&seen[..end]).to_string();
                let header = |name: &str| {
                    head.lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
                        })
                        .unwrap_or_default()
                };
                let want: usize = header("content-length").parse().unwrap_or(0);
                let mut got = seen.len() - end;
                while got < want {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => got += n,
                    }
                }
                let path = head
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let body = format!(
                    "len={got};path={path};xff={};tag={tag}",
                    header("x-forwarded-for")
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    port
}

fn config(proxy_port: u16, backend_port: u16, mail_addr: Option<String>) -> ProxyConfig {
    ProxyConfig {
        http_port: proxy_port,
        https_port: None,
        platform_domain: "test.local".to_string(),
        cert_manager: None,
        api_addr: None,
        storage_addr: None,
        auth_addr: None,
        mail_addr,
        domains: None,
        activity_tracker: None,
        wake_callback: None,
        db_wake_callback: None,
        backend_port,
        relay_idle_timeout: Duration::from_secs(600),
        max_concurrent_upgrades: 64,
        http_listener: None,
        https_listener: None,
        db_auth_callback: None,
        db_relay_registry: None,
        db_max_concurrent: 1024,
        db_preauth_max: 256,
        db_preauth_per_ip_max: 32,
        db_max_per_project: 64,
        static_edge: None,
        mail_setup: false,
        files: None,
        vm_ends: Default::default(),
        mail_dav: None,
    }
}

/// A bound loopback listener for the proxy, and its port. The listener itself goes to
/// `serve` via `http_listener`: binding, dropping and re-binding the port races parallel tests.
async fn proxy_listener() -> (TcpListener, u16) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

/// POST `len` bytes to `host` → (status line, body).
async fn post(proxy_port: u16, host: &str, len: usize) -> (String, String) {
    let mut sock = None;
    for _ in 0..100 {
        if let Ok(s) = TcpStream::connect(("127.0.0.1", proxy_port)).await {
            sock = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut sock = sock.expect("proxy never came up");
    let head = format!(
        "POST /v1/send/raw HTTP/1.1\r\nHost: {host}\r\nX-Forwarded-For: 6.6.6.6\r\n\
         Content-Length: {len}\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(head.as_bytes()).await.unwrap();
    let chunk = vec![b'a'; 1024 * 1024];
    let mut left = len;
    while left > 0 {
        let n = left.min(chunk.len());
        sock.write_all(&chunk[..n]).await.unwrap();
        left -= n;
    }
    let mut all = Vec::new();
    timeout(Duration::from_secs(20), sock.read_to_end(&mut all))
        .await
        .expect("timed out reading response")
        .unwrap();
    let text = String::from_utf8_lossy(&all).to_string();
    let status = text.lines().next().unwrap_or_default().to_string();
    let body = text
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .to_string();
    (status, body)
}

#[tokio::test]
async fn mail_host_streams_a_large_send_to_the_edge() {
    let edge = spawn_backend("edge").await;
    let tenant = spawn_backend("tenant").await;
    let (listener, proxy_port) = proxy_listener().await;
    // A (impossible, since `mail` is reserved) tenant claim on `mail` must still lose to the edge.
    let domains = new_domain_map();
    domains.write().await.insert(
        "mail".into(),
        DomainTarget {
            project_id: "p".into(),
            site: None,
            acme_delegation: None,
        },
    );
    let routes = new_routing_table();
    routes
        .write()
        .await
        .insert("mail".into(), "127.0.0.1".into());
    let mut cfg = config(proxy_port, tenant, Some(format!("127.0.0.1:{edge}")));
    cfg.http_listener = Some(listener);
    cfg.domains = Some(domains);
    let tok = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(serve(cfg, routes, tok.clone()));

    let (status, body) = post(proxy_port, "mail.test.local", BODY).await;
    assert!(status.contains("200"), "{status}");
    assert!(body.contains(&format!("len={BODY};")), "{body}");
    // Absolute-form request target, as for every infra host; the path is what matters.
    assert!(body.contains("/v1/send/raw;"), "{body}");
    assert!(body.ends_with("tag=edge"), "{body}");
    assert!(
        body.contains("xff=127.0.0.1;"),
        "client XFF replaced, not passed: {body}"
    );

    tok.cancel();
    let _ = timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn mail_host_without_an_edge_is_not_routed() {
    let (listener, proxy_port) = proxy_listener().await;
    let tenant = spawn_backend("tenant").await;
    let tok = tokio_util::sync::CancellationToken::new();
    let mut cfg = config(proxy_port, tenant, None);
    cfg.http_listener = Some(listener);
    let task = tokio::spawn(serve(cfg, new_routing_table(), tok.clone()));
    let (status, body) = post(proxy_port, "mail.test.local", 10).await;
    assert!(status.contains("404"), "{status} {body}");
    tok.cancel();
    let _ = timeout(Duration::from_secs(5), task).await;
}

//! The platform's `/_jkbase/` namespace is never reachable through the public proxy: on every
//! tenant host — platform subdomain, custom domain, wildcard — a request for it gets a bare 404
//! before the host is resolved, activity is stamped, or a hibernated VM is woken, and the backend
//! never sees it, in any encoded or odd form. Ordinary paths on the same hosts still forward.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jkbase_proxy::{
    ActivityTracker, DomainTarget, ProxyConfig, WakeCallback, new_domain_map, new_routing_table,
    serve,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;
use tokio::time::timeout;

/// Records each request head it receives and answers `200 backend`.
async fn spawn_backend(seen: Arc<Mutex<Vec<String>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut head = Vec::new();
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).into_owned());
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nbackend",
                    )
                    .await;
            });
        }
    });
    port
}

fn recording_wake(calls: Arc<Mutex<Vec<String>>>) -> WakeCallback {
    Arc::new(move |project_id: String| {
        calls.lock().unwrap().push(project_id);
        Box::pin(async move { Ok("127.0.0.1".to_string()) })
    })
}

/// Send `target` raw (so odd forms reach the proxy unmodified) → (status line, body).
async fn send(proxy_port: u16, host: &str, target: &str) -> (String, String) {
    let mut sock = None;
    for _ in 0..100 {
        if let Ok(s) = TcpStream::connect(("127.0.0.1", proxy_port)).await {
            sock = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut sock = sock.expect("proxy never came up");
    sock.write_all(
        format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    let mut all = Vec::new();
    timeout(Duration::from_secs(5), sock.read_to_end(&mut all))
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

fn target(project: &str) -> DomainTarget {
    DomainTarget {
        project_id: project.to_string(),
        site: None,
        acme_delegation: None,
    }
}

#[tokio::test]
async fn control_namespace_is_refused_on_every_tenant_host_without_waking() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let backend_port = spawn_backend(seen.clone()).await;
    // Pre-bound and handed to `serve` (never bind-drop-rebind: a parallel test can take the port).
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();

    // `running` is up (routed); `shop.example.com` (custom) and `*.games.example.org`
    // (wildcard) belong to a hibernated project the proxy would have to wake.
    let domains = new_domain_map();
    {
        let mut d = domains.write().await;
        d.insert("running".to_string(), target("running"));
        d.insert("shop.example.com".to_string(), target("sleepy"));
        d.insert("*.games.example.org".to_string(), target("sleepy"));
    }
    let routes = new_routing_table();
    routes
        .write()
        .await
        .insert("running".to_string(), "127.0.0.1".to_string());
    let wakes = Arc::new(Mutex::new(Vec::new()));
    let activity: ActivityTracker = Arc::new(RwLock::new(HashMap::<String, Instant>::new()));
    let cfg = ProxyConfig {
        http_port: proxy_port,
        https_port: None,
        platform_domain: "test.local".to_string(),
        cert_manager: None,
        api_addr: None,
        storage_addr: None,
        auth_addr: None,
        mail_addr: None,
        domains: Some(domains),
        activity_tracker: Some(activity.clone()),
        wake_callback: Some(recording_wake(wakes.clone())),
        db_wake_callback: None,
        backend_port,
        relay_idle_timeout: Duration::from_secs(600),
        max_concurrent_upgrades: 64,
        http_listener: Some(proxy_listener),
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
    };
    tokio::spawn(async move {
        let _ = serve(cfg, routes, tokio_util::sync::CancellationToken::new()).await;
    });

    let hosts = [
        "running.test.local",
        "shop.example.com",
        "a.games.example.org",
        "unclaimed.example.net",
    ];
    let targets = [
        "/_jkbase/logs?since=18446744073709551615",
        "/_jkbase/logs",
        "/_jkbase/health",
        "/_jkbase/health?disk=7",
        "/_jkbase/sync",
        "/_jkbase/resync-clock",
        "/_jkbase/db/status",
        "/_jkbase/mail",
        "/_jkbase",
        "//_jkbase/logs",
        "/x/../_jkbase/logs",
        "/%5fjkbase/logs",
        "/_jkbase%2flogs",
        "/%255Fjkbase/logs",
        "/_JKBASE/logs",
        "/_jkbase;x/logs",
        "http://running.test.local/_jkbase/logs",
    ];
    for host in hosts {
        for t in targets {
            let (status, body) = send(proxy_port, host, t).await;
            assert!(status.contains(" 404 "), "{host} {t}: {status}");
            assert_eq!(body, "not found", "{host} {t}: the 404 must name nothing");
        }
    }
    assert!(
        seen.lock().unwrap().is_empty(),
        "a control path reached a backend"
    );
    assert!(wakes.lock().unwrap().is_empty(), "a control path woke a VM");
    assert!(
        activity.read().await.is_empty(),
        "a control path stamped activity"
    );

    // The same hosts still serve ordinary paths, including look-alikes outside the namespace.
    for (host, path) in [
        ("running.test.local", "/"),
        ("running.test.local", "/api/_jkbase/logs"),
        ("shop.example.com", "/_jkbasex"),
        ("a.games.example.org", "/index.html"),
    ] {
        let (status, body) = send(proxy_port, host, path).await;
        assert!(status.contains(" 200 "), "{host} {path}: {status}");
        assert_eq!(body, "backend");
    }
    assert_eq!(seen.lock().unwrap().len(), 4);
    assert_eq!(*wakes.lock().unwrap(), vec!["sleepy", "sleepy"]);
}

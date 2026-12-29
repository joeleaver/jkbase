//! `autoconfig.{domain}` and `autodiscover.{domain}`: with mailboxes on, one path each reaches the
//! control API and nothing is woken; with them off they are names like any other.

use jkbase_proxy::{DomainTarget, ProxyConfig, new_domain_map, new_routing_table, serve};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_util::sync::{CancellationToken, DropGuard};

/// Answers each request with its own tag and the head it got.
async fn backend(tag: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut seen, mut buf) = (Vec::new(), [0u8; 4096]);
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                        _ => return,
                    }
                }
                let body = format!("{tag}: {}", String::from_utf8_lossy(&seen));
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all((head + &body).as_bytes()).await;
            });
        }
    });
    port
}

struct Proxy {
    port: u16,
    wakes: Arc<AtomicUsize>,
    _stop: DropGuard,
}

/// A proxy where a tenant has had the site `autoconfig` since before the name was reserved, and
/// `autodiscover`, whose VM sleeps.
async fn proxy(mail_setup: bool) -> Proxy {
    let (api, tenant) = (backend("api").await, backend("tenant").await);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (domains, routes) = (new_domain_map(), new_routing_table());
    for host in ["autoconfig", "autodiscover", "autoconfig.a.example"] {
        let target = DomainTarget {
            project_id: "p".into(),
            site: None,
            acme_delegation: None,
        };
        domains.write().await.insert(host.into(), target);
    }
    for host in ["autoconfig", "autoconfig.a.example"] {
        let ip = "127.0.0.1".to_string();
        routes.write().await.insert(host.into(), ip);
    }
    let wakes = Arc::new(AtomicUsize::new(0));
    let woken = wakes.clone();
    let config = ProxyConfig {
        http_port: port,
        https_port: None,
        platform_domain: "test.local".into(),
        cert_manager: None,
        api_addr: Some(format!("127.0.0.1:{api}")),
        storage_addr: None,
        auth_addr: None,
        mail_addr: None,
        domains: Some(domains),
        activity_tracker: None,
        wake_callback: Some(Arc::new(move |_| {
            woken.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("127.0.0.1".to_string()) })
        })),
        db_wake_callback: None,
        backend_port: tenant,
        relay_idle_timeout: Duration::from_secs(600),
        max_concurrent_upgrades: 64,
        http_listener: Some(listener),
        https_listener: None,
        db_auth_callback: None,
        db_relay_registry: None,
        db_max_concurrent: 1024,
        db_preauth_max: 256,
        db_preauth_per_ip_max: 32,
        db_max_per_project: 64,
        static_edge: None,
        mail_setup,
        files: None,
        vm_ends: Default::default(),
        mail_dav: None,
    };
    let stop = CancellationToken::new();
    tokio::spawn(serve(config, routes, stop.clone()));
    Proxy {
        port,
        wakes,
        _stop: stop.drop_guard(),
    }
}

/// The status and the body.
async fn ask(p: &Proxy, method: &str, host: &str, path: &str) -> (u16, String) {
    let mut sock = TcpStream::connect(("127.0.0.1", p.port)).await.unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Basic c2VjcmV0\r\n\
         Cookie: c2VjcmV0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    sock.write_all(head.as_bytes()).await.unwrap();
    let mut all = Vec::new();
    timeout(Duration::from_secs(20), sock.read_to_end(&mut all))
        .await
        .expect("an answer")
        .unwrap();
    let text = String::from_utf8_lossy(&all).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, body.to_string())
}

const CONFIG: &str = "/mail/config-v1.1.xml?emailaddress=jo%40a.example";
const DISCOVER: &str = "/Autodiscover/Autodiscover.xml";

#[tokio::test]
async fn one_path_each_reaches_the_api_and_wakes_nothing() {
    let p = proxy(true).await;
    let (s, body) = ask(&p, "GET", "autoconfig.test.local", CONFIG).await;
    assert!(s == 200 && body.starts_with("api: GET "), "{s} {body}");
    assert!(body.contains(CONFIG), "{body}");
    assert!(!body.contains("c2VjcmV0"), "no password goes on: {body}");
    let (s, body) = ask(&p, "POST", "autodiscover.test.local", DISCOVER).await;
    assert!(s == 200 && body.starts_with("api: POST "), "{s} {body}");
    assert!(body.contains("/mail/autodiscover.xml "), "{body}");

    for host in ["autoconfig.test.local", "autodiscover.test.local"] {
        for path in ["/", "/login", "/projects", "/mail/setup", "/health"] {
            for method in ["GET", "POST"] {
                let (s, body) = ask(&p, method, host, path).await;
                assert_eq!((s, body.as_str()), (404, "not found"), "{method} {path}");
            }
        }
    }
    assert_eq!(p.wakes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_customers_own_names_stay_theirs() {
    let p = proxy(true).await;
    let (s, body) = ask(&p, "GET", "autoconfig.a.example", CONFIG).await;
    assert!(s == 200 && body.starts_with("tenant: "), "{s} {body}");
}

#[tokio::test]
async fn while_off_they_are_names_like_any_other() {
    let p = proxy(false).await;
    let (s, body) = ask(&p, "GET", "autoconfig.test.local", CONFIG).await;
    assert!(s == 200 && body.starts_with("tenant: "), "{s} {body}");
    let (s, body) = ask(&p, "POST", "autodiscover.test.local", DISCOVER).await;
    assert!(s == 200 && body.starts_with("tenant: "), "{s} {body}");
    assert_eq!(p.wakes.load(Ordering::SeqCst), 1);
}

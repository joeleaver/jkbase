//! What a client says in the platform's name never reaches an app: requests through a real
//! `serve()` to a backend that answers with the request it got, byte for byte.

use std::time::Duration;

use jkbase_proxy::{DomainTarget, ProxyConfig, new_domain_map, new_routing_table, serve};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

/// Whether `seen` is a whole request: its head, and a chunked body up to the end of its trailers.
fn whole(seen: &[u8]) -> bool {
    let text = String::from_utf8_lossy(seen).to_ascii_lowercase();
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return false;
    };
    !head.contains("transfer-encoding: chunked")
        || body.contains("0\r\n") && body.ends_with("\r\n\r\n")
}

async fn spawn_mirror_backend() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut seen = Vec::new();
                while !whole(&seen) {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    seen.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&seen).await;
            });
        }
    });
    port
}

/// The proxy's port, in front of one project whose host `app.example.com` is its site `games`.
async fn spawn_proxy() -> u16 {
    let backend_port = spawn_mirror_backend().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (domains, routes) = (new_domain_map(), new_routing_table());
    let host = "app.example.com".to_string();
    let target = DomainTarget {
        project_id: "p".to_string(),
        site: Some("games".to_string()),
        acme_delegation: None,
    };
    domains.write().await.insert(host.clone(), target);
    routes.write().await.insert(host, "127.0.0.1".to_string());
    let config = ProxyConfig {
        http_port: port,
        https_port: None,
        platform_domain: "test.local".to_string(),
        cert_manager: None,
        api_addr: None,
        storage: None,
        auth_addr: None,
        mail_addr: None,
        domains: Some(domains),
        activity_tracker: None,
        wake_callback: None,
        db_wake_callback: None,
        backend_port,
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
        mail_setup: false,
        files: None,
        vm_ends: Default::default(),
        mail_dav: None,
    };
    let shutdown = tokio_util::sync::CancellationToken::new();
    tokio::spawn(serve(config, routes, shutdown));
    port
}

/// What the app got of a request with these lines after `Host`, lowercased, `_` as `-` (as CGI
/// has it).
async fn arrives(port: u16, method: &str, rest: &str) -> String {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!("{method} /functions/f HTTP/1.1\r\nHost: app.example.com\r\n{rest}");
    sock.write_all(req.as_bytes()).await.unwrap();
    let (mut all, mut buf) = (Vec::new(), [0u8; 4096]);
    loop {
        let read = timeout(Duration::from_secs(5), sock.read(&mut buf)).await;
        let n = read.expect("timed out reading the answer").unwrap();
        all.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&all).to_ascii_lowercase();
        assert!(n > 0, "closed early: {text}");
        if let Some((head, got)) = text.split_once("\r\n\r\n") {
            assert!(head.starts_with("http/1.1 200"), "{head}");
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "));
            if got.len() >= len.expect("a length").trim().parse().unwrap() {
                return got.replace('_', "-");
            }
        }
    }
}

/// The platform's headers in `got`: only the site the proxy itself stamped may be there.
fn platform_lines(got: &str) -> Vec<&str> {
    got.lines().filter(|l| l.contains("x-jkbase-")).collect()
}

#[tokio::test]
async fn no_header_in_the_platforms_name_comes_in_from_outside() {
    let port = spawn_proxy().await;
    const STAMPED: [&str; 1] = ["x-jkbase-site: games"];
    let forged = "x-jkbase-trigger: schedule\r\nX-JKBASE-Trigger: mail\r\n\
                  X_Jkbase_Trigger: mail\r\nx-jkbase_site: other\r\nX-Jkbase-Site: other\r\n\
                  x-jkbase-db-secret: s\r\nx-jkbase-anything-new: 1\r\nX-Kept: yes\r\n";

    let got = arrives(port, "POST", &format!("{forged}Content-Length: 0\r\n\r\n")).await;
    assert_eq!(platform_lines(&got), STAMPED, "{got}");
    assert!(got.contains("x-kept: yes"), "{got}");

    // Named in `Connection`, the proxy's own stamp would be the app's to delete.
    let named = "Connection: keep-alive, X-Jkbase-Site, x_jkbase_trigger\r\n\r\n";
    let got = arrives(port, "GET", named).await;
    assert_eq!(platform_lines(&got), STAMPED, "{got}");
    assert!(got.contains("connection: keep-alive"), "{got}");

    // A WebSocket's handshake: filtered alike, and still a handshake.
    let ws = format!("{forged}Connection: Upgrade\r\nUpgrade: websocket\r\n\r\n");
    let got = arrives(port, "GET", &ws).await;
    assert_eq!(platform_lines(&got), STAMPED, "{got}");
    assert!(got.contains("connection: upgrade"), "{got}");
    assert!(got.contains("upgrade: websocket"), "{got}");

    // Trailers are held to the same names.
    for (named, sent) in [
        (
            "X-Sum, X-Jkbase-Trigger, X_Real_IP",
            "X-Jkbase-Trigger: mail\r\nX_Real_IP: 1.2.3.4",
        ),
        ("X-Sum", "X-Jkbase-Trigger: mail\r\nX_Jkbase_Trigger: mail"),
    ] {
        let trailers = format!(
            "Trailer: {named}\r\nTransfer-Encoding: chunked\r\n\r\n\
             2\r\nhi\r\n0\r\nX-Sum: 7\r\n{sent}\r\n\r\n"
        );
        let got = arrives(port, "POST", &trailers).await;
        assert_eq!(platform_lines(&got), STAMPED, "{got}");
        assert!(got.contains("x-sum: 7"), "{got}");
        assert!(!got.contains("1.2.3.4"), "{got}");
    }
}

/// The proxy speaks for every request's headers, so an app is offered no HTTP inside an upgrade.
#[tokio::test]
async fn an_upgrade_to_http_is_not_offered_to_an_app() {
    let port = spawn_proxy().await;
    for (offer, left) in [
        ("h2c", None),
        ("H2C-14", None),
        ("SPDY/3.1", None),
        ("HTTP/2.0", None),
        ("TLS/1.2, h2c", None),
        ("h2c, websocket", Some("upgrade: websocket")),
        ("websocket", Some("upgrade: websocket")),
        ("chat/2", Some("upgrade: chat/2")),
    ] {
        let rest = format!(
            "Connection: Upgrade, HTTP2-Settings\r\nHTTP2-Settings: AAMAAABk\r\n\
             Upgrade: {offer}\r\n\r\n"
        );
        let got = arrives(port, "GET", &rest).await;
        let upgrades: Vec<&str> = got.lines().filter(|l| l.starts_with("upgrade:")).collect();
        assert_eq!(upgrades, Vec::from_iter(left), "offered {offer}: {got}");
    }
}

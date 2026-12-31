//! The static edge end to end, through the real proxy and a stand-in VM: compare mode never
//! changes what the visitor gets and counts every difference; serve mode answers from the
//! host's tree without touching the VM, asleep or not, and meters what it sends.

mod compare;
mod compressed;
mod limits;
mod serving;
mod sleeping;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jkbase_common::served_deployment::{ServedDeployment, ServedDeployments};
use jkbase_common::static_edge_switch::{Answers, StaticEdgeSwitch, SwitchSettings};
use jkbase_proxy::edge::{EdgeConfig, EdgeMode, EdgeStatsSnapshot, ReadLimitsConfig, StaticEdge};
use jkbase_proxy::{
    DomainTarget, ProxyConfig, WakeCallback, new_domain_map, new_routing_table, serve,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const HOST: &str = "shop.example.com";
const PROJECT: &str = "app";

/// The stand-in VM: answers each path with a canned raw response (head and body), counting hits.
#[derive(Clone, Default)]
struct Vm {
    answers: Arc<Mutex<HashMap<String, String>>>,
    hits: Arc<AtomicUsize>,
}

impl Vm {
    fn answer(&self, path: &str, content_type: &str, body: &str) {
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nCache-Control: no-cache\r\n\
             Accept-Ranges: bytes\r\nETag: \"vm-etag\"\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        );
        self.answers.lock().unwrap().insert(path.to_string(), raw);
    }

    async fn spawn(&self) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let vm = self.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let vm = vm.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let mut seen = Vec::new();
                    while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => seen.extend_from_slice(&buf[..n]),
                        }
                    }
                    vm.hits.fetch_add(1, Ordering::SeqCst);
                    let line = String::from_utf8_lossy(&seen)
                        .lines()
                        .next()
                        .unwrap()
                        .to_string();
                    // The proxy sends the absolute form (`http://ip:port/path`).
                    let target = line.split(' ').nth(1).unwrap_or("/");
                    let path = match target.strip_prefix("http://") {
                        Some(rest) => rest.find('/').map_or("/", |i| &rest[i..]),
                        None => target,
                    }
                    .to_string();
                    let raw = vm.answers.lock().unwrap().get(&path).cloned().unwrap_or_else(|| {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    });
                    let _ = sock.write_all(raw.as_bytes()).await;
                });
            }
        });
        port
    }
}

struct Setup {
    hosting: PathBuf,
    served: ServedDeployments,
    edge: StaticEdge,
    switch: StaticEdgeSwitch,
    vm: Vm,
    /// How often the wake seam was asked.
    wakes: Arc<AtomicUsize>,
    proxy_port: u16,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.hosting);
    }
}

fn tree(hosting: &std::path::Path, version: u64) -> PathBuf {
    let t = hosting
        .join(PROJECT)
        .join("deployments")
        .join(format!("v{version}"));
    std::fs::create_dir_all(&t).unwrap();
    t
}

fn serve_entry(served: &ServedDeployments, version: u64) {
    served
        .sync::<()>(PROJECT, || {
            Ok(Some(ServedDeployment {
                deployment_id: format!("{version:032x}"),
                version,
                activated_at: 1_700_000_000,
            }))
        })
        .unwrap();
}

/// A proxy with `PROJECT`'s VM `running` (routed) or asleep (a wake routes it), the edge in `mode`, sampling every request.
async fn setup(tag: &str, mode: EdgeMode, serve_projects: &[&str], running: bool) -> Setup {
    setup_limited(
        tag,
        mode,
        serve_projects,
        running,
        ReadLimitsConfig::default(),
    )
    .await
}

async fn setup_limited(
    tag: &str,
    mode: EdgeMode,
    serve_projects: &[&str],
    running: bool,
    limits: ReadLimitsConfig,
) -> Setup {
    let hosting = std::env::temp_dir().join(format!("edge-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&hosting);
    std::fs::create_dir_all(&hosting).unwrap();
    let served = ServedDeployments::default();
    let switch = StaticEdgeSwitch::default();
    let edge = StaticEdge::new(
        EdgeConfig {
            hosting_dir: hosting.clone(),
            mode,
            serve_projects: serve_projects
                .iter()
                .map(|s| s.to_string())
                .collect::<HashSet<_>>(),
            switch: switch.clone(),
            sample_one_in: 1,
            max_compares: 8,
            limits,
        },
        served.clone(),
    )
    .unwrap();
    let vm = Vm::default();
    let backend_port = vm.spawn().await;
    // Pre-bound and handed to `serve` (never bind-drop-rebind: a parallel test can take the port).
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let domains = new_domain_map();
    domains.write().await.insert(
        HOST.to_string(),
        DomainTarget {
            project_id: PROJECT.to_string(),
            site: None,
            acme_delegation: None,
        },
    );
    let routes = new_routing_table();
    if running {
        routes
            .write()
            .await
            .insert(HOST.to_string(), "127.0.0.1".to_string());
    }
    let wakes = Arc::new(AtomicUsize::new(0));
    let (woken, routes_too) = (wakes.clone(), routes.clone());
    let wake: WakeCallback = Arc::new(move |project: String| {
        assert_eq!(project, PROJECT);
        woken.fetch_add(1, Ordering::SeqCst);
        let routes = routes_too.clone();
        Box::pin(async move {
            let ip = "127.0.0.1".to_string();
            routes.write().await.insert(HOST.to_string(), ip.clone());
            Ok(ip)
        })
    });
    let cfg = ProxyConfig {
        http_port: proxy_port,
        https_port: None,
        platform_domain: "test.local".to_string(),
        cert_manager: None,
        api_addr: None,
        storage: None,
        auth_addr: None,
        mail_addr: None,
        domains: Some(domains),
        activity_tracker: None,
        wake_callback: Some(wake),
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
        static_edge: Some(edge.clone()),
        mail_setup: false,
        files: None,
        vm_ends: Default::default(),
        mail_dav: None,
    };
    tokio::spawn(async move {
        let _ = serve(cfg, routes, tokio_util::sync::CancellationToken::new()).await;
    });
    Setup {
        hosting,
        served,
        edge,
        switch,
        vm,
        wakes,
        proxy_port,
    }
}

/// A connection to the proxy, once it is up.
async fn connect(port: u16) -> TcpStream {
    for _ in 0..100 {
        if let Ok(s) = TcpStream::connect(("127.0.0.1", port)).await {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("proxy never came up");
}

/// `(status line, raw head, body)`.
async fn send(port: u16, method: &str, path: &str) -> (String, String, String) {
    send_with(port, method, path, "").await
}

/// [`send`] with more header lines, each ending in CRLF.
async fn send_with(port: u16, method: &str, path: &str, headers: &str) -> (String, String, String) {
    let (head, body) = send_raw(port, method, path, headers).await;
    let status = head.lines().next().unwrap_or_default().to_string();
    (status, head, String::from_utf8_lossy(&body).to_string())
}

/// `(raw head, body)`, the body as the bytes it is.
async fn send_raw(port: u16, method: &str, path: &str, headers: &str) -> (String, Vec<u8>) {
    let mut sock = connect(port).await;
    sock.write_all(
        format!("{method} {path} HTTP/1.1\r\nHost: {HOST}\r\n{headers}Connection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    let mut all = Vec::new();
    timeout(Duration::from_secs(5), sock.read_to_end(&mut all))
        .await
        .expect("timed out reading response")
        .unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n");
    let head = end.unwrap_or(all.len());
    let body = all.get(head + 4..).unwrap_or_default().to_vec();
    (String::from_utf8_lossy(&all[..head]).to_string(), body)
}

/// Wait until the background comparisons have settled to `want`.
async fn stats_reach(
    edge: &StaticEdge,
    want: impl Fn(&EdgeStatsSnapshot) -> bool,
) -> EdgeStatsSnapshot {
    for _ in 0..250 {
        let s = edge.stats().snapshot();
        if want(&s) {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("stats never settled: {:?}", edge.stats().snapshot());
}

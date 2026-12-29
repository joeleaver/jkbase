//! The static edge end to end, through the real proxy and a stand-in VM: compare mode never
//! changes what the visitor gets and counts every difference; serve mode answers from the
//! host's tree without touching the VM, asleep or not, and meters what it sends.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use jkbase_common::served_deployment::{ServedDeployment, ServedDeployments};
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
    let edge = StaticEdge::new(
        EdgeConfig {
            hosting_dir: hosting.clone(),
            mode,
            serve_projects: serve_projects
                .iter()
                .map(|s| s.to_string())
                .collect::<HashSet<_>>(),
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
        storage_addr: None,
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
        mail_dav: None,
    };
    tokio::spawn(async move {
        let _ = serve(cfg, routes, tokio_util::sync::CancellationToken::new()).await;
    });
    Setup {
        hosting,
        served,
        edge,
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
    let text = String::from_utf8_lossy(&all).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.lines().next().unwrap_or_default().to_string();
    (status, head.to_string(), body.to_string())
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

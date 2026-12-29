//! What becomes of the visits a VM was handed when it is stopped. The backend stands in for the VMs of
//! every project, old and new, at one address: like a killed VM, it leaves its connections open and says
//! nothing on them.

use jkbase_proxy::{
    DomainTarget, ProxyConfig, RoutingTable, VmEnds, new_domain_map, new_routing_table, serve,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::timeout;

const SOON: Duration = Duration::from_millis(300);
const LATE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Vms {
    /// Whether a request to `/` is answered.
    answer: AtomicBool,
    asked: AtomicUsize,
    /// The streams go on to their end.
    go_on: Notify,
}

async fn read_head(sock: &mut TcpStream) -> String {
    let mut seen = Vec::new();
    while !seen.ends_with(b"\r\n\r\n") {
        match timeout(LATE, sock.read_u8()).await.expect("no head") {
            Ok(b) => seen.push(b),
            Err(_) => break,
        }
    }
    String::from_utf8(seen).unwrap()
}

impl Vms {
    fn run_at(self: Arc<Self>, address: TcpListener) {
        tokio::spawn(async move {
            while let Ok((sock, _)) = address.accept().await {
                let v = self.clone();
                tokio::spawn(async move { v.handle(sock).await });
            }
        });
    }

    async fn handle(&self, mut sock: TcpStream) {
        let head = read_head(&mut sock).await;
        let answers = self.answer.load(Ordering::SeqCst);
        self.asked.fetch_add(1, Ordering::SeqCst);
        // The proxy names the whole URL.
        let url = head.split(' ').nth(1).unwrap_or_default();
        let answer: &[u8] = match url.rsplit('/').next().unwrap_or_default() {
            "stream" => b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\none\r\n",
            "ws" => {
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\none"
            }
            _ if answers => b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nnew",
            _ => b"",
        };
        sock.write_all(answer).await.unwrap();
        self.go_on.notified().await;
        let _ = sock.write_all(b"3\r\ntwo\r\n0\r\n\r\n").await;
    }
}

struct Lab {
    vms: Arc<Vms>,
    ends: VmEnds,
    routes: RoutingTable,
    wakes: Arc<AtomicUsize>,
    port: u16,
    backend_port: u16,
}

/// Projects `a` and `b`, both up.
async fn lab() -> Lab {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    let vms = Arc::new(Vms::default());
    vms.clone().run_at(backend);
    let (domains, routes) = (new_domain_map(), new_routing_table());
    for project in ["a", "b"] {
        let host = format!("{project}.example.com");
        let target = DomainTarget {
            project_id: project.into(),
            site: None,
            acme_delegation: None,
        };
        domains.write().await.insert(host.clone(), target);
        routes.write().await.insert(host, "127.0.0.1".into());
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (ends, wakes) = (VmEnds::default(), Arc::new(AtomicUsize::new(0)));
    let woken = wakes.clone();
    let cfg = ProxyConfig {
        http_port: port,
        https_port: None,
        platform_domain: "test.local".into(),
        cert_manager: None,
        api_addr: None,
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
        vm_ends: ends.clone(),
        mail_dav: None,
    };
    let table = routes.clone();
    tokio::spawn(async move {
        let _ = serve(cfg, table, tokio_util::sync::CancellationToken::new()).await;
    });
    Lab {
        vms,
        ends,
        routes,
        wakes,
        port,
        backend_port,
    }
}

impl Lab {
    async fn visit(&self, project: &str, request: &str, headers: &str) -> TcpStream {
        let mut sock = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let head = format!("{request} HTTP/1.1\r\nHost: {project}.example.com\r\n{headers}\r\n");
        sock.write_all(head.as_bytes()).await.unwrap();
        sock
    }

    /// Until the VMs have been asked `n` times in all.
    async fn asked(&self, n: usize) {
        let asked = async {
            while self.vms.asked.load(Ordering::SeqCst) < n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(LATE, asked).await.expect("the VM was never asked");
    }
}

async fn read_until(sock: &mut TcpStream, end: &str) -> String {
    let mut seen = String::new();
    while !seen.ends_with(end) {
        let b = timeout(LATE, sock.read_u8()).await;
        let b = b.unwrap_or_else(|_| panic!("it hangs after {seen:?}"));
        seen.push(b.unwrap_or_else(|_| panic!("it ended after {seen:?}")) as char);
    }
    seen
}

/// All that comes until the connection ends, by a reset too.
async fn read_to_end(sock: &mut TcpStream) -> String {
    let mut seen = Vec::new();
    let _ = timeout(LATE, sock.read_to_end(&mut seen))
        .await
        .expect("it hangs");
    String::from_utf8(seen).unwrap()
}

#[tokio::test]
async fn a_held_get_goes_to_the_next_vm_and_a_held_post_ends() {
    let lab = lab().await;
    let mut get = lab.visit("a", "GET /", "").await;
    let mut post = lab.visit("a", "POST /", "Content-Length: 0\r\n").await;
    lab.asked(2).await;
    lab.vms.answer.store(true, Ordering::SeqCst);
    lab.ends.over("a");
    let served = read_until(&mut get, "new").await;
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");
    let refused = read_until(&mut post, "carried out").await;
    assert!(refused.starts_with("HTTP/1.1 502"), "{refused}");
    // The POST only once.
    assert_eq!(lab.vms.asked.load(Ordering::SeqCst), 3);
}

/// While a deploy boots the next VM, its address refuses. Visits of before and of meanwhile wait for it,
/// whatever their method, and only then: an app that is up and refuses fails at once.
#[tokio::test]
async fn visits_wait_for_the_vm_a_deploy_boots() {
    let lab = lab().await;
    let mut held = lab.visit("a", "GET /", "").await;
    lab.asked(1).await;
    lab.vms.answer.store(true, Ordering::SeqCst);
    let next = "127.0.0.2";
    let host = "a.example.com".to_string();
    lab.routes.write().await.insert(host, next.into());
    let gap = lab.ends.gap("a");
    lab.ends.over("a");
    let mut post = lab.visit("a", "POST /", "Content-Length: 2\r\n").await;
    post.write_all(b"hi").await.unwrap();
    for sock in [&mut held, &mut post] {
        assert!(timeout(SOON, sock.read_u8()).await.is_err(), "no wait");
    }
    let up = TcpListener::bind((next, lab.backend_port)).await.unwrap();
    lab.vms.clone().run_at(up);
    drop(gap);
    for sock in [&mut held, &mut post] {
        let served = read_until(sock, "new").await;
        assert!(served.starts_with("HTTP/1.1 200"), "{served}");
    }
    assert_eq!(lab.wakes.load(Ordering::SeqCst), 0);

    let host = "b.example.com".to_string();
    lab.routes.write().await.insert(host, "127.0.0.3".into());
    let mut refused = lab.visit("b", "GET /", "").await;
    read_until(&mut refused, "bad gateway").await;
}

/// An app that never answers and goes to sleep over it is woken by the same visit once, not for ever.
#[tokio::test]
async fn a_visit_wakes_a_sleeping_app_once() {
    let lab = lab().await;
    let mut get = lab.visit("a", "GET /", "").await;
    lab.asked(1).await;
    lab.routes.write().await.remove("a.example.com");
    lab.ends.asleep("a");
    lab.asked(2).await;
    lab.ends.asleep("a");
    let refused = read_until(&mut get, "carried out").await;
    assert!(refused.starts_with("HTTP/1.1 502"), "{refused}");
    assert_eq!(lab.wakes.load(Ordering::SeqCst), 1);
    assert_eq!(lab.vms.asked.load(Ordering::SeqCst), 2);
}

/// A sleep leaves begun answers and WebSockets as they are; the VM's end cuts them off, short of the
/// last chunk. Another project's go on to theirs.
#[tokio::test]
async fn what_has_begun_ends_incomplete_with_its_own_vm() {
    let lab = lab().await;
    let mut ours = lab.visit("a", "GET /stream", "").await;
    let upgrade = "Upgrade: websocket\r\nConnection: Upgrade\r\n";
    let mut socket = lab.visit("a", "GET /ws", upgrade).await;
    let mut theirs = lab.visit("b", "GET /stream", "").await;
    read_until(&mut ours, "one\r\n").await;
    read_until(&mut socket, "one").await;
    read_until(&mut theirs, "one\r\n").await;

    lab.ends.asleep("a");
    for sock in [&mut ours, &mut socket] {
        assert!(timeout(SOON, sock.read_u8()).await.is_err(), "it ended");
    }
    lab.ends.over("a");
    assert_eq!(read_to_end(&mut ours).await, "");
    assert_eq!(read_to_end(&mut socket).await, "");
    lab.vms.go_on.notify_waiters();
    read_until(&mut theirs, "two\r\n0\r\n\r\n").await;
}

//! A scripted mail VM behind the real proxy, an ordinary site beside it, and clients in front.

use async_trait::async_trait;
use jkbase_proxy::mail_dav::{DavLimits, MailDavConfig};
use jkbase_proxy::mail_ports::sessions::MailSessions;
use jkbase_proxy::mail_ports::standing::Standings;
use jkbase_proxy::mail_ports::{MailBackend, MailLookup, MailRoute, RunningVm};
use jkbase_proxy::{
    ActivityTracker, DomainTarget, ProxyConfig, WakeError, new_domain_map, new_routing_table, serve,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio_util::sync::CancellationToken;

pub const NAME: &str = "mbx-0a.mail.test.local";
pub const VM: &str = "shop.mail";
pub const OK: &str = "HTTP/1.1 207 Multi-Status\r\nContent-Length: 2\r\n\r\nok";
pub const WRONG: &str = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
/// Jo's app password, or anything else in its place: only the VM can tell.
pub const LOGIN: &str = "Authorization: Basic am86eA==\r\n";

/// The control plane: `mbx-0a` is `shop.mail`, unless it is shut, and `mbx-0c` is `blog.mail`, at
/// the same address; the rest are unknown.
#[derive(Default)]
pub struct Plane {
    pub shut: AtomicBool,
    pub asleep: AtomicBool,
    /// Askings whether it runs, and after how many of them it has stopped, or is another start of
    /// it; 0: never.
    pub asked: AtomicUsize,
    pub gone_after: AtomicUsize,
    pub replaced_after: AtomicUsize,
    pub wakes: AtomicUsize,
    /// A wake never ends.
    pub stuck: AtomicBool,
    /// Nor does the question whether it runs.
    pub busy: AtomicBool,
    /// Names asked, and after how many of them it is shut; 0: never.
    pub finds: AtomicUsize,
    pub shut_after: AtomicUsize,
}

#[async_trait]
impl MailBackend for Plane {
    fn find(&self, mbx_id: &str) -> MailLookup {
        let finds = self.finds.fetch_add(1, Ordering::SeqCst) + 1;
        let shut_after = self.shut_after.load(Ordering::SeqCst);
        if shut_after != 0 && finds > shut_after {
            return MailLookup::TryAgain;
        }
        match mbx_id {
            "mbx-0a" if self.shut.load(Ordering::SeqCst) => MailLookup::TryAgain,
            "mbx-0a" => MailLookup::Serve(MailRoute {
                project_id: "shop".into(),
                vm_id: VM.into(),
            }),
            "mbx-0c" => MailLookup::Serve(MailRoute {
                project_id: "blog".into(),
                vm_id: "blog.mail".into(),
            }),
            _ => MailLookup::Unknown,
        }
    }
    async fn wake(&self, vm_id: &str) -> Result<String, WakeError> {
        assert!([VM, "blog.mail"].contains(&vm_id));
        if self.stuck.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.asleep.swap(false, Ordering::SeqCst) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
        Ok("127.0.0.1".into())
    }
    async fn running(&self, vm_id: &str) -> Option<RunningVm> {
        assert!([VM, "blog.mail"].contains(&vm_id));
        let asked = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let past = |after: &AtomicUsize| {
            let after = after.load(Ordering::SeqCst);
            after != 0 && asked > after
        };
        if self.busy.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let runs = !self.asleep.load(Ordering::SeqCst) && !past(&self.gone_after);
        runs.then(|| RunningVm {
            address: "127.0.0.1".into(),
            incarnation: if past(&self.replaced_after) { 2 } else { 1 },
        })
    }
}

/// What the VM got: who the host said it was, the head and the length of the body.
#[derive(Debug, Clone)]
pub struct Seen {
    pub client: String,
    pub head: String,
    pub body: usize,
}

pub struct Host {
    pub proxy: SocketAddr,
    pub plane: Arc<Plane>,
    pub sessions: Arc<MailSessions>,
    pub standings: Arc<Standings>,
    pub activity: ActivityTracker,
    /// The VM's next answers, all the same; empty: it says nothing.
    pub answer: Arc<Mutex<String>>,
    pub seen: Arc<Mutex<Vec<Seen>>>,
    /// Connections to the VM, and those it still has.
    pub dialled: Arc<AtomicUsize>,
    pub open: Arc<AtomicUsize>,
    _stop: tokio_util::sync::DropGuard,
}

pub fn quick() -> DavLimits {
    DavLimits {
        silence: Duration::from_millis(400),
        connect: Duration::from_secs(2),
        body: 100_000,
        ..Default::default()
    }
}

impl Host {
    /// `limits`: `None` leaves the feature off.
    pub async fn start(limits: Option<DavLimits>) -> Host {
        let site = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = site.local_addr().unwrap().port();
        tokio::spawn(site_answers(site));
        let vm = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let vm_port = vm.local_addr().unwrap().port();

        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = front.local_addr().unwrap();
        let (domains, routes) = (new_domain_map(), new_routing_table());
        let target = DomainTarget {
            project_id: "blog".into(),
            site: None,
            acme_delegation: None,
        };
        for host in ["blog", "own.example"] {
            domains.write().await.insert(host.into(), target.clone());
            routes.write().await.insert(host.into(), "127.0.0.1".into());
        }
        let stop = CancellationToken::new();
        let host = Host {
            proxy,
            plane: Arc::default(),
            sessions: MailSessions::new(),
            standings: Arc::new(Standings::new(&limits.clone().unwrap_or_default())),
            activity: Arc::default(),
            answer: Arc::new(Mutex::new(OK.into())),
            seen: Arc::default(),
            dialled: Arc::default(),
            open: Arc::default(),
            _stop: stop.clone().drop_guard(),
        };
        let config = ProxyConfig {
            http_port: 0,
            https_port: None,
            platform_domain: "test.local".into(),
            cert_manager: None,
            api_addr: None,
            storage: None,
            auth_addr: None,
            mail_addr: None,
            domains: Some(domains),
            activity_tracker: Some(host.activity.clone()),
            wake_callback: None,
            db_wake_callback: None,
            backend_port,
            relay_idle_timeout: Duration::from_secs(600),
            max_concurrent_upgrades: 64,
            http_listener: Some(front),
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
            mail_dav: limits.map(|limits| MailDavConfig {
                backend: host.plane.clone(),
                names: Default::default(),
                sessions: host.sessions.clone(),
                standings: host.standings.clone(),
                limits,
                vm_port,
            }),
        };
        tokio::spawn(serve(config, routes, stop));
        let (answer, seen) = (host.answer.clone(), host.seen.clone());
        let (dialled, open) = (host.dialled.clone(), host.open.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = vm.accept().await {
                dialled.fetch_add(1, Ordering::SeqCst);
                open.fetch_add(1, Ordering::SeqCst);
                let (answer, seen, open) = (answer.clone(), seen.clone(), open.clone());
                tokio::spawn(async move {
                    let _ = vm_answers(stream, &answer, &seen).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        host
    }

    pub fn says(&self, answer: impl Into<String>) {
        *self.answer.lock().unwrap() = answer.into();
    }

    /// Send as it is, from 127.0.0.`n`.
    pub async fn send(&self, n: u8, request: &[u8]) -> TcpStream {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, n], 0).into()).unwrap();
        let mut stream = socket.connect(self.proxy).await.unwrap();
        // The proxy may answer and close before it has all.
        let _ = stream.write_all(request).await;
        stream
    }

    /// The whole answer to a request with these header lines, each with its line end.
    pub async fn ask(&self, n: u8, line: &str, headers: &str) -> String {
        self.ask_host(n, NAME, line, headers).await
    }

    pub async fn ask_host(&self, n: u8, host: &str, line: &str, headers: &str) -> String {
        let request =
            format!("{line} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{headers}\r\n");
        rest(self.send(n, request.as_bytes()).await).await
    }

    pub async fn status(&self, n: u8, line: &str, headers: &str) -> u16 {
        status(&self.ask(n, line, headers).await)
    }

    pub fn wakes(&self) -> usize {
        self.plane.wakes.load(Ordering::SeqCst)
    }

    pub fn dialled(&self) -> usize {
        self.dialled.load(Ordering::SeqCst)
    }

    pub async fn stamped(&self) -> bool {
        self.activity.read().await.contains_key(VM)
    }

    /// Nothing is left of any request, on either side.
    pub async fn all_gone(&self) {
        until(|| self.sessions.cut_vm(VM) == 0 && self.open.load(Ordering::SeqCst) == 0).await;
    }
}

pub fn status(answer: &str) -> u16 {
    let code = answer.split(' ').nth(1).and_then(|s| s.parse().ok());
    code.unwrap_or_else(|| panic!("no answer: {answer:?}"))
}

pub async fn rest(mut stream: TcpStream) -> String {
    let mut all = Vec::new();
    let read = stream.read_to_end(&mut all);
    let _ = tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("an end");
    String::from_utf8_lossy(&all).into_owned()
}

pub async fn until(mut done: impl FnMut() -> bool) {
    let wait = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .expect("in time");
}

async fn head(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await?);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

async fn vm_answers(
    mut stream: TcpStream,
    answer: &Mutex<String>,
    seen: &Mutex<Vec<Seen>>,
) -> std::io::Result<()> {
    let mut proxy = [0; 16];
    stream.read_exact(&mut proxy).await?;
    let mut rest = vec![0; usize::from(u16::from_be_bytes([proxy[14], proxy[15]]))];
    stream.read_exact(&mut rest).await?;
    let client = format!("{}.{}.{}.{}", rest[0], rest[1], rest[2], rest[3]);
    let head = head(&mut stream).await?;
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok());
    let mut body = vec![0; length.unwrap_or(0)];
    stream.read_exact(&mut body).await?;
    // Before it counts as seen: a test then changes the next one's answer, not this one's.
    let answer = answer.lock().unwrap().clone();
    seen.lock().unwrap().push(Seen {
        client,
        head,
        body: body.len(),
    });
    stream.write_all(answer.as_bytes()).await?;
    // Until the host has had enough.
    while stream.read(&mut [0; 1024]).await? > 0 {}
    Ok(())
}

/// An ordinary site: says what it was asked.
async fn site_answers(listener: TcpListener) {
    while let Ok((mut stream, _)) = listener.accept().await {
        tokio::spawn(async move {
            let head = head(&mut stream).await?;
            // The proxy asks with a whole address; its port is this test's own.
            let line = head.lines().next().unwrap_or_default();
            let here = format!("http://{}", stream.local_addr()?);
            let line = line.replace(&here, "");
            let answer = format!(
                "HTTP/1.1 200 OK\r\nX-Site: blog\r\nContent-Length: {}\r\n\r\n{line}",
                line.len()
            );
            stream.write_all(answer.as_bytes()).await
        });
    }
}

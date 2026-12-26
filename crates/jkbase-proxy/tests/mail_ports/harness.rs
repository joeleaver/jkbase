//! A scripted mail VM behind the real ports, and a client in front of them.

use async_trait::async_trait;
use jkbase_proxy::mail_ports::sessions::MailSessions;
use jkbase_proxy::mail_ports::standing::Standings;
use jkbase_proxy::mail_ports::{
    MailBackend, MailLimits, MailLookup, MailPort, MailPortsConfig, MailRoute, RunningVm, serve,
};
use jkbase_proxy::{ActivityTracker, WakeError};
use rcgen::{CertificateParams, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_util::sync::CancellationToken;

pub const NAME: &str = "mbx-0a.mail.example.test";
pub const VM: &str = "shop.mail";

type Answers = Box<dyn FnMut(&str) -> MailLookup + Send>;

/// The control plane: `mbx-0a` is `shop.mail`, `mbx-0b` is closed for now, the rest unknown.
pub struct Plane {
    pub answers: Mutex<Answers>,
    pub wakes: AtomicUsize,
    /// Taken by the next wake, which then waits for it.
    pub hold_wake: Mutex<Option<Arc<Notify>>>,
    pub refuse_wake: Mutex<Option<WakeError>>,
    /// The VM that runs, how often that was asked, and the asking that is never answered.
    pub runs: Mutex<Option<RunningVm>>,
    pub asked: AtomicUsize,
    pub stuck_at: AtomicUsize,
}

pub fn vm_at(address: &str, incarnation: u64) -> Option<RunningVm> {
    let address = address.into();
    Some(RunningVm {
        address,
        incarnation,
    })
}

pub fn shop() -> MailLookup {
    MailLookup::Serve(MailRoute {
        project_id: "shop".into(),
        vm_id: VM.into(),
    })
}

impl Default for Plane {
    fn default() -> Self {
        Plane {
            answers: Mutex::new(Box::new(|id| match id {
                "mbx-0a" => shop(),
                "mbx-0b" => MailLookup::TryAgain,
                _ => MailLookup::Unknown,
            })),
            wakes: AtomicUsize::new(0),
            hold_wake: Mutex::new(None),
            refuse_wake: Mutex::new(None),
            runs: Mutex::new(vm_at("127.0.0.1", 1)),
            asked: AtomicUsize::new(0),
            stuck_at: AtomicUsize::new(usize::MAX),
        }
    }
}

#[async_trait]
impl MailBackend for Plane {
    fn find(&self, mbx_id: &str) -> MailLookup {
        (self.answers.lock().unwrap())(mbx_id)
    }
    async fn running(&self, vm_id: &str) -> Option<RunningVm> {
        assert_eq!(vm_id, VM);
        let asked = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        if asked == self.stuck_at.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.runs.lock().unwrap().clone()
    }
    async fn wake(&self, vm_id: &str) -> Result<String, WakeError> {
        assert_eq!(vm_id, VM);
        self.wakes.fetch_add(1, Ordering::SeqCst);
        let hold = self.hold_wake.lock().unwrap().take();
        if let Some(hold) = hold {
            hold.notified().await;
        }
        match self.refuse_wake.lock().unwrap().take() {
            Some(e) => Err(e),
            None => Ok("127.0.0.1".into()),
        }
    }
}

/// The host's side, running.
pub struct Host {
    pub plane: Arc<Plane>,
    pub sessions: Arc<MailSessions>,
    pub standings: Arc<Standings>,
    pub activity: ActivityTracker,
    /// 993, 465, 587.
    pub ports: [SocketAddr; 3],
    /// Connections the VM got: the address in the PROXY header, the header, the stream past it.
    pub vm: mpsc::UnboundedReceiver<(SocketAddr, Vec<u8>, TcpStream)>,
    pub vm_port: u16,
    pub shutdown: CancellationToken,
    pub serving: JoinHandle<()>,
    roots: Arc<RootCertStore>,
    tls: [Arc<ServerConfig>; 2],
}

pub fn quick() -> MailLimits {
    MailLimits {
        new_per_minute: 1000,
        handshake: Duration::from_millis(700),
        wake: Duration::from_secs(2),
        connect: Duration::from_millis(500),
        linger: Duration::from_millis(300),
        ..Default::default()
    }
}

impl Host {
    /// Its VM speaks `greeting` on every connection once it has the PROXY header.
    pub async fn start(limits: MailLimits, greeting: &'static str) -> Host {
        let mut std_listeners = Vec::new();
        for _ in 0..3 {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.set_nonblocking(true).unwrap();
            std_listeners.push(l);
        }
        Host::start_on(limits, greeting, std_listeners).await
    }

    pub async fn start_on(
        limits: MailLimits,
        greeting: &'static str,
        listeners: Vec<std::net::TcpListener>,
    ) -> Host {
        let _ = rustls::crypto::ring::default_provider().install_default();
        // One certificate for any name, so that the name check is the ports' own.
        let key = KeyPair::generate().unwrap();
        let names = [
            "*.mail.example.test",
            "mail.example.test",
            "shop.example.test",
            "a.b.mail.example.test",
            "mbx-0a.db.example.test",
            "*.evil.test",
        ];
        let params = CertificateParams::new(names.map(String::from).to_vec()).unwrap();
        let cert: CertificateDer<'static> = params.self_signed(&key).unwrap().der().clone();
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone()).unwrap();
        let tls = ["imap", "smtp"].map(|alpn| {
            let key = PrivateKeyDer::Pkcs8(key.serialize_der().into());
            let mut c = ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], key)
                .unwrap();
            c.alpn_protocols = vec![alpn.into()];
            Arc::new(c)
        });

        let vm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let vm_port = vm_listener.local_addr().unwrap().port();
        let (tx, vm) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = vm_listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let Some((client, header)) = proxy_header(&mut s).await else {
                        return;
                    };
                    s.write_all(greeting.as_bytes()).await.unwrap();
                    let _ = tx.send((client, header, s));
                });
            }
        });

        let mut host = Host {
            plane: Arc::default(),
            sessions: MailSessions::new(),
            standings: Arc::new(Standings::new(&Default::default())),
            activity: Default::default(),
            ports: [0, 1, 2].map(|i: usize| listeners[i].local_addr().unwrap()),
            vm,
            vm_port,
            shutdown: CancellationToken::new(),
            serving: tokio::spawn(async {}),
            roots: Arc::new(roots),
            tls,
        };
        host.serve_on(limits, listeners);
        host
    }

    /// What a server start does, on listeners it was handed.
    pub fn serve_on(&mut self, limits: MailLimits, listeners: Vec<std::net::TcpListener>) {
        let ports = [MailPort::Imaps, MailPort::Submissions, MailPort::Submission];
        let listeners = ports
            .into_iter()
            .zip(listeners)
            .map(|(p, l)| (p, TcpListener::from_std(l).unwrap()))
            .collect();
        self.shutdown = CancellationToken::new();
        let config = MailPortsConfig {
            domain: "example.test".into(),
            imap_tls: self.tls[0].clone(),
            smtp_tls: self.tls[1].clone(),
            backend: self.plane.clone(),
            sessions: self.sessions.clone(),
            standings: self.standings.clone(),
            activity: Some(self.activity.clone()),
            limits,
            vm_imap_port: self.vm_port,
            vm_submission_port: self.vm_port,
        };
        self.serving = tokio::spawn(serve(config, listeners, self.shutdown.clone()));
    }

    pub fn tls_client(&self, alpn: &[&str], sni: bool) -> TlsConnector {
        let mut c = ClientConfig::builder()
            .with_root_certificates(self.roots.clone())
            .with_no_client_auth();
        c.alpn_protocols = alpn.iter().map(|a| a.as_bytes().to_vec()).collect();
        c.enable_sni = sni;
        TlsConnector::from(Arc::new(c))
    }

    /// TLS over `tcp` as a client of `name`.
    pub async fn secure(
        &self,
        tcp: TcpStream,
        name: &str,
    ) -> std::io::Result<TlsStream<TcpStream>> {
        let name = ServerName::try_from(name.to_string()).unwrap();
        self.tls_client(&[], true).connect(name, tcp).await
    }

    pub async fn imaps(&self, name: &str) -> TlsStream<TcpStream> {
        let tcp = TcpStream::connect(self.ports[0]).await.unwrap();
        self.secure(tcp, name).await.unwrap()
    }

    /// An IMAP client from `127.0.0.<n>`.
    pub async fn imaps_from(&self, n: u8) -> std::io::Result<TlsStream<TcpStream>> {
        let tcp = dial_from(n, self.ports[0]).await?;
        self.secure(tcp, NAME).await
    }

    /// 587 up to where TLS starts.
    pub async fn starttls(&self) -> TcpStream {
        let mut tcp = TcpStream::connect(self.ports[2]).await.unwrap();
        expect(&mut tcp, "220 mail.example.test ESMTP\r\n").await;
        tcp.write_all(b"EHLO laptop\r\n").await.unwrap();
        expect(
            &mut tcp,
            "250-mail.example.test\r\n250-ENHANCEDSTATUSCODES\r\n250 STARTTLS\r\n",
        )
        .await;
        tcp.write_all(b"STARTTLS\r\n").await.unwrap();
        expect(&mut tcp, "220 2.0.0 Ready to start TLS\r\n").await;
        tcp
    }

    pub fn wakes(&self) -> usize {
        self.plane.wakes.load(Ordering::SeqCst)
    }

    pub async fn no_sessions(&self) {
        until(|| self.sessions.conn_count(VM) == 0).await;
    }
}

pub async fn dial_from(n: u8, to: SocketAddr) -> std::io::Result<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    socket.bind(SocketAddr::from(([127, 0, 0, n], 0)))?;
    socket.connect(to).await
}

async fn proxy_header(s: &mut TcpStream) -> Option<(SocketAddr, Vec<u8>)> {
    let mut head = vec![0; 16];
    s.read_exact(&mut head).await.ok()?;
    assert_eq!(&head[..14], b"\r\n\r\n\0\r\nQUIT\n\x21\x11");
    let mut body = vec![0; u16::from_be_bytes([head[14], head[15]]).into()];
    s.read_exact(&mut body).await.ok()?;
    let ip: [u8; 4] = body[..4].try_into().unwrap();
    let port = u16::from_be_bytes([body[8], body[9]]);
    head.extend(body);
    Some((SocketAddr::from((ip, port)), head))
}

/// Generous: only a hang meets it.
pub async fn soon<T>(f: impl Future<Output = T>) -> T {
    let r = tokio::time::timeout(Duration::from_secs(20), f).await;
    r.expect("took too long")
}

pub async fn until(mut done: impl FnMut() -> bool) {
    soon(async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
}

pub async fn expect<S: AsyncRead + Unpin>(io: &mut S, text: &str) {
    let mut got = vec![0; text.len()];
    soon(io.read_exact(&mut got)).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&got), text);
}

/// Everything until the end of the connection, however it ends.
pub async fn rest<S: AsyncRead + Unpin>(io: &mut S) -> String {
    let mut got = Vec::new();
    let _ = soon(io.read_to_end(&mut got)).await;
    String::from_utf8_lossy(&got).into()
}

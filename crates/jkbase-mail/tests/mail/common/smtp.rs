//! A raw SMTP client and a server on a loopback port: the tests speak bytes, so they can send
//! exactly what a hostile sender would (bare LFs, pipelined plaintext, overlong lines).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use jkbase_mail::api::{Pool, PoolLimits};
use jkbase_mail::smtp::{self, Envelope, Handler, Reply, SessionInfo, SmtpConfig, TlsSource};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// Long enough for a loaded CI box, short enough that a hang fails fast.
const READ_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Client<S> {
    io: BufReader<S>,
}

impl Client<TcpStream> {
    pub async fn connect(addr: SocketAddr) -> Client<TcpStream> {
        Client::new(TcpStream::connect(addr).await.unwrap())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    pub fn new(s: S) -> Client<S> {
        Client {
            io: BufReader::new(s),
        }
    }

    pub fn into_inner(self) -> S {
        assert!(self.io.buffer().is_empty(), "unread server bytes");
        self.io.into_inner()
    }

    pub async fn send(&mut self, bytes: &[u8]) {
        self.io.get_mut().write_all(bytes).await.unwrap();
        self.io.get_mut().flush().await.unwrap();
    }

    /// Send, ignoring a write error (the server may already have closed on us).
    pub async fn send_lossy(&mut self, bytes: &[u8]) {
        let _ = self.io.get_mut().write_all(bytes).await;
        let _ = self.io.get_mut().flush().await;
    }

    /// One reply, all its lines: `(code, text of every line joined by \n)`. `None` at EOF.
    pub async fn reply(&mut self) -> Option<(u16, String)> {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(READ_TIMEOUT, self.io.read_line(&mut line))
                .await
                .expect("reply timed out")
                .ok()?;
            if n == 0 {
                return None;
            }
            assert!(line.ends_with("\r\n"), "reply line not CRLF: {line:?}");
            let line = line.trim_end().to_string();
            let last = line.as_bytes().get(3) != Some(&b'-');
            let code: u16 = line[..3].parse().unwrap();
            lines.push(line[4.min(line.len())..].to_string());
            if last {
                return Some((code, lines.join("\n")));
            }
        }
    }

    /// The next reply's code (panics at EOF).
    pub async fn code(&mut self) -> u16 {
        self.reply().await.expect("connection closed").0
    }

    /// Send a command line and return the reply's code.
    pub async fn cmd(&mut self, line: &str) -> u16 {
        self.send(format!("{line}\r\n").as_bytes()).await;
        self.code().await
    }

    /// The server has closed: EOF (or a reset) with nothing more to read.
    pub async fn closed(&mut self) -> bool {
        let mut b = [0u8; 64];
        match tokio::time::timeout(READ_TIMEOUT, self.io.read(&mut b)).await {
            Ok(Ok(0)) | Ok(Err(_)) => true,
            Ok(Ok(_)) => false,
            Err(_) => false,
        }
    }

    /// Read and discard until EOF; `true` if it came (a TLS alert may come first).
    pub async fn eof(&mut self) -> bool {
        let mut b = [0u8; 512];
        loop {
            match tokio::time::timeout(READ_TIMEOUT, self.io.read(&mut b)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return true,
                Ok(Ok(_)) => {}
                Err(_) => return false,
            }
        }
    }

    /// Banner and EHLO.
    pub async fn hello(&mut self) {
        assert_eq!(self.code().await, 220);
        assert_eq!(self.cmd("EHLO client.example").await, 250);
    }
}

/// What the recording handler saw.
#[derive(Clone, Debug)]
pub struct Got {
    pub from: String,
    pub to: Vec<String>,
    pub message: Vec<u8>,
    pub tls: bool,
}

/// Accepts any recipient but `refuse@…` (550) and records each message.
#[derive(Default)]
pub struct Recorder {
    pub got: Mutex<Vec<Got>>,
}

impl Recorder {
    pub fn messages(&self) -> Vec<Got> {
        self.got.lock().unwrap().clone()
    }
}

#[async_trait]
impl Handler for Recorder {
    type Rcpt = ();
    type Conn = ();

    async fn rcpt(&self, _: &(), _: &SessionInfo, _: &Envelope<()>, to: &str) -> Result<(), Reply> {
        if to.starts_with("refuse@") {
            return Err(Reply::new(550, "5.1.1", "no such recipient"));
        }
        Ok(())
    }

    async fn data(
        &self,
        _: &mut (),
        info: &SessionInfo,
        env: Envelope<()>,
        message: Vec<u8>,
    ) -> Reply {
        self.got.lock().unwrap().push(Got {
            from: env.from,
            to: env.recipients.into_iter().map(|(r, _)| r).collect(),
            message,
            tls: info.tls,
        });
        Reply::new(250, "2.0.0", "queued")
    }
}

pub fn limits(per_ip: usize) -> PoolLimits {
    PoolLimits {
        total_bytes: 256 << 20,
        total_requests: 100,
        client_bytes: 128 << 20,
        client_requests: per_ip,
        process_bytes: 0,
        client_process_bytes: 0,
    }
}

pub struct Server {
    pub addr: SocketAddr,
    pub stop: watch::Sender<bool>,
    pub task: tokio::task::JoinHandle<()>,
}

pub async fn start<H: Handler>(
    cfg: SmtpConfig,
    handler: Arc<H>,
    tls: Option<Arc<TlsSource>>,
    limits: PoolLimits,
) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(smtp::serve(
        listener,
        Arc::new(cfg),
        handler,
        tls,
        Pool::new(limits),
        rx,
    ));
    Server { addr, stop, task }
}

/// A self-signed `mx.test` certificate: (chain PEM, key PEM, DER for a client's root store).
pub fn self_signed() -> (String, String, Vec<u8>) {
    let kp = rcgen::KeyPair::generate().unwrap();
    let params = rcgen::CertificateParams::new(vec!["mx.test".into()]).unwrap();
    let cert = params.self_signed(&kp).unwrap();
    (cert.pem(), kp.serialize_pem(), cert.der().to_vec())
}

/// A TLS client that trusts only `der`.
pub fn tls_connector(der: Vec<u8>) -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der.into()).unwrap();
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(cfg))
}

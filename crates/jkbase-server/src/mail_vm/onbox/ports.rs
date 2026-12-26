//! Clients at the host's own ports (docs/mailbox-client-ports.md), with a real mail VM behind them.

use super::Keeper;
use super::client::{Imap, User};
use crate::boot::mailbox_ports::backend;
use base64::Engine;
use jkbase_common::mailbox::{IMAP_PORT, SUBMISSION_PORT};
use jkbase_control::store::Store;
use jkbase_proxy::mail_ports::standing::Standings;
use jkbase_proxy::mail_ports::{MailLimits, MailPort, MailPortsConfig, serve};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, StreamOwned};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const CERT: &str = "ports.der";

/// The server's part: the ports as `boot::mailbox_ports` serves them, on loopback and with a
/// certificate of our own. Their numbers: IMAP, submission, submission after STARTTLS.
pub(super) async fn open(keeper: &Keeper, store: Store, data: &Path) -> Vec<u16> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let key = rcgen::KeyPair::generate().unwrap();
    let name = format!("*.mail.{}", keeper.about.domain);
    let params = rcgen::CertificateParams::new(vec![name]).unwrap();
    let cert = params.self_signed(&key).unwrap().der().clone();
    std::fs::write(data.join(CERT), &cert).unwrap();
    let tls = |alpn: &str| {
        let key = PrivateKeyDer::Pkcs8(key.serialize_der().into());
        let mut tls = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        tls.alpn_protocols = vec![alpn.into()];
        Arc::new(tls)
    };
    let wake = crate::wake::app_wake_callback(
        keeper.platform.clone(),
        keeper.routing.clone(),
        keeper.domains.clone(),
        keeper.shipper.clone(),
    );
    let config = MailPortsConfig {
        domain: keeper.about.domain.clone(),
        imap_tls: tls("imap"),
        smtp_tls: tls("smtp"),
        backend: backend(store, keeper.platform.clone(), wake),
        sessions: keeper.sessions.clone(),
        standings: Arc::new(Standings::new(&Default::default())),
        activity: None,
        limits: MailLimits::default(),
        vm_imap_port: IMAP_PORT,
        vm_submission_port: SUBMISSION_PORT,
    };
    let (mut listeners, mut numbers) = (Vec::new(), Vec::new());
    for port in [MailPort::Imaps, MailPort::Submissions, MailPort::Submission] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        numbers.push(l.local_addr().unwrap().port());
        listeners.push((port, l));
    }
    tokio::spawn(serve(config, listeners, Default::default()));
    numbers
}

pub(super) type Tls = StreamOwned<ClientConnection, TcpStream>;

pub(super) fn dial(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let wait = Some(Duration::from_secs(60));
    stream.set_read_timeout(wait).unwrap();
    stream.set_write_timeout(wait).unwrap();
    stream
}

pub(super) fn tls(data: &Path, name: &str, stream: TcpStream) -> Tls {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = RootCertStore::empty();
    let cert = std::fs::read(data.join(CERT)).unwrap();
    roots.add(CertificateDer::from(cert)).unwrap();
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(name.to_string()).unwrap();
    let session = ClientConnection::new(Arc::new(config), name).unwrap();
    StreamOwned::new(session, stream)
}

/// One whole answer, which must have this code.
fn answer(from: &mut impl BufRead, code: &str) -> String {
    let mut all = String::new();
    loop {
        let mut line = String::new();
        let n = from.read_line(&mut line).unwrap();
        assert!(n > 0 && line.starts_with(code), "{code}: {all}{line}");
        all += &line;
        if line.as_bytes().get(3) == Some(&b' ') {
            return all;
        }
    }
}

fn say<S: Read + Write>(smtp: &mut BufReader<S>, line: &str, code: &str) -> String {
    write!(smtp.get_mut(), "{line}\r\n").unwrap();
    smtp.get_mut().flush().unwrap();
    answer(smtp, code)
}

/// Logs in; the VM's own greeting is `smtp`'s first line unless `greeted`.
fn submission(mut smtp: BufReader<Tls>, user: &User, greeted: bool) {
    if !greeted {
        answer(&mut smtp, "220");
    }
    let can = say(&mut smtp, "EHLO phone.example", "250");
    assert!(can.contains("AUTH") && !can.contains("STARTTLS"), "{can}");
    let login = format!("\0{}\0{}", user.address, user.password);
    let login = base64::engine::general_purpose::STANDARD.encode(login);
    say(&mut smtp, &format!("AUTH PLAIN {login}"), "235");
    say(&mut smtp, "QUIT", "221");
}

/// A customer's mail program at each port of `ports`. The VM sleeps when the first one connects.
pub(super) fn clients(data: &Path, name: &str, ports: &[u16], user: &User) {
    let mut imap = Imap::login(tls(data, name, dial(ports[0])), user);
    let had = imap.count();
    assert!(had >= 1, "the mail from before");
    imap.append(500, 1 << 20).unwrap();
    assert_eq!(imap.count(), had + 1);
    println!("ports: IMAP woke the VM, logged in, stored 1 MiB");

    submission(BufReader::new(tls(data, name, dial(ports[1]))), user, false);
    println!("ports: submission logged in");

    let mut plain = BufReader::new(dial(ports[2]));
    answer(&mut plain, "220");
    say(&mut plain, "EHLO phone.example", "250");
    say(&mut plain, "STARTTLS", "220");
    let after = BufReader::new(tls(data, name, plain.into_inner()));
    submission(after, user, true);
    println!("ports: submission after STARTTLS logged in");
}

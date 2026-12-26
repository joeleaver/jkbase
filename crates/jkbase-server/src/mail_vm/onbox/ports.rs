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
    let standings = Arc::new(Standings::new(&Default::default()));
    tokio::spawn(crate::mail_vm::wrong_passwords::run(
        keeper.platform.clone(),
        standings.clone(),
        keeper.sessions.clone(),
    ));
    let config = MailPortsConfig {
        domain: keeper.about.domain.clone(),
        imap_tls: tls("imap"),
        smtp_tls: tls("smtp"),
        backend: backend(store, keeper.platform.clone(), wake),
        sessions: keeper.sessions.clone(),
        standings,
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
    dial_from(1, port)
}

/// A client whose address is 127.0.0.`host`.
pub(super) fn dial_from(host: u8, port: u16) -> TcpStream {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build();
    let stream = rt.unwrap().block_on(async {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, host], 0).into()).unwrap();
        let stream = socket.connect(([127, 0, 0, 1], port).into()).await.unwrap();
        stream.into_std().unwrap()
    });
    stream.set_nonblocking(false).unwrap();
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

/// Signs in at the submission port and leaves; `Err` with what it is told instead of a welcome, or
/// the answer to its password.
pub(super) fn may_submit(stream: Tls, user: &User) -> Result<(), String> {
    let mut smtp = BufReader::new(stream);
    let mut hears = |line: Option<&str>| {
        if let Some(line) = line {
            write!(smtp.get_mut(), "{line}\r\n").map_err(|e| e.to_string())?;
        }
        loop {
            let mut said = String::new();
            match smtp.read_line(&mut said) {
                Ok(n) if n > 0 && said.as_bytes().get(3) == Some(&b'-') => {}
                Ok(n) if n > 0 && said.starts_with('2') => return Ok(()),
                Ok(n) if n > 0 => return Err(said),
                other => return Err(format!("the connection ended: {other:?}")),
            }
        }
    };
    hears(None)?;
    hears(Some("EHLO phone.example"))?;
    let login = format!("\0{}\0{}", user.address, user.password);
    let login = base64::engine::general_purpose::STANDARD.encode(login);
    hears(Some(&format!("AUTH PLAIN {login}")))
}

/// `user` sends a letter called `subject` to somebody outside, at the submission port.
pub(super) fn sends(data: &Path, name: &str, port: u16, user: &User, subject: &str) {
    let mut smtp = BufReader::new(tls(data, name, dial(port)));
    answer(&mut smtp, "220");
    say(&mut smtp, "EHLO phone.example", "250");
    let login = format!("\0{}\0{}", user.address, user.password);
    let login = base64::engine::general_purpose::STANDARD.encode(login);
    say(&mut smtp, &format!("AUTH PLAIN {login}"), "235");
    let from = &user.address;
    say(&mut smtp, &format!("MAIL FROM:<{from}>"), "250");
    say(&mut smtp, "RCPT TO:<ann@else.example>", "250");
    say(&mut smtp, "DATA", "354");
    let letter = format!(
        "From: {from}\r\nTo: ann@else.example\r\nSubject: {subject}\r\n\
         Message-ID: <{subject}@shop.example>\r\n\r\nhi\r\n."
    );
    say(&mut smtp, &letter, "250");
    say(&mut smtp, "QUIT", "221");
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

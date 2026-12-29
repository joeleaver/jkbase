//! The SMTP core over a real socket: the state machine, framing (smuggling, line limits), size
//! limits while streaming, admission, timeouts, the drain and STARTTLS.

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use common::smtp::{Client, Recorder, limits, self_signed, start, tls_connector};
use jkbase_mail::smtp::{SmtpConfig, TlsSource};
use tokio::net::TcpStream;

fn cfg() -> SmtpConfig {
    SmtpConfig::new("mx.test", 10_000)
}

async fn plain() -> (common::smtp::Server, Arc<Recorder>) {
    let rec = Arc::new(Recorder::default());
    (start(cfg(), rec.clone(), None, limits(10)).await, rec)
}

#[tokio::test]
async fn ehlo_capabilities_and_order() {
    let (srv, _) = plain().await;
    let mut c = Client::connect(srv.addr).await;
    let (code, banner) = c.reply().await.unwrap();
    assert_eq!((code, banner.as_str()), (220, "mx.test ESMTP"));
    assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 503, "EHLO first");
    c.send(b"EHLO client.example\r\n").await;
    let (code, caps) = c.reply().await.unwrap();
    assert_eq!(code, 250);
    let caps: Vec<&str> = caps.lines().skip(1).collect();
    assert_eq!(
        caps,
        [
            "PIPELINING",
            "SIZE 10000",
            "8BITMIME",
            "SMTPUTF8",
            "ENHANCEDSTATUSCODES"
        ],
        "no STARTTLS without a certificate, no AUTH/CHUNKING/VRFY"
    );
    assert_eq!(c.cmd("RCPT TO:<x@y.example>").await, 503, "MAIL first");
    assert_eq!(c.cmd("DATA").await, 503);
    assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 250);
    assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 503, "nested MAIL");
    assert_eq!(c.cmd("DATA").await, 554, "no recipients");
    assert_eq!(c.cmd("RSET").await, 250);
    assert_eq!(c.cmd("HELO again.example").await, 250);
    assert_eq!(c.cmd("QUIT").await, 221);
    assert!(c.closed().await);
}

#[tokio::test]
async fn pipelined_transaction_is_answered_in_order_and_unstuffed() {
    let (srv, rec) = plain().await;
    let mut c = Client::connect(srv.addr).await;
    assert_eq!(c.code().await, 220);
    c.send(
        b"EHLO c.example\r\nMAIL FROM:<a@b.example>\r\nRCPT TO:<x@y.example>\r\n\
          RCPT TO:<refuse@y.example>\r\nRCPT TO:<z@y.example>\r\nDATA\r\n",
    )
    .await;
    let codes = [
        c.code().await,
        c.code().await,
        c.code().await,
        c.code().await,
        c.code().await,
        c.code().await,
    ];
    assert_eq!(codes, [250, 250, 250, 550, 250, 354]);
    c.send(b"Subject: t\r\n\r\n..leading dot\r\n.\r\n").await;
    assert_eq!(c.code().await, 250);
    let got = rec.messages();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].from, "a@b.example");
    assert_eq!(got[0].to, ["x@y.example", "z@y.example"]);
    assert_eq!(got[0].message, b"Subject: t\r\n\r\n.leading dot\r\n");
    // A second message on the same session.
    assert_eq!(c.cmd("MAIL FROM:<>").await, 250, "null reverse-path");
    assert_eq!(c.cmd("RCPT TO:<x@y.example>").await, 250);
    assert_eq!(
        c.cmd("RCPT TO:<X@y.example>").await,
        250,
        "duplicate, kept once"
    );
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(b"b\r\n.\r\n").await;
    assert_eq!(c.code().await, 250);
    assert_eq!(rec.messages()[1].to, ["x@y.example"]);
    assert_eq!(rec.messages()[1].from, "");
    // One mailbox in another spelling (U-label for its A-label) is a duplicate too: one copy.
    assert_eq!(c.cmd("MAIL FROM:<> SMTPUTF8").await, 250);
    assert_eq!(c.cmd("RCPT TO:<a@xn--bcher-kva.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<A@bücher.example>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(b"c\r\n.\r\n").await;
    assert_eq!(c.code().await, 250);
    assert_eq!(rec.messages()[2].to, ["a@xn--bcher-kva.example"]);
}

/// Every way of ending DATA other than `CRLF . CRLF` that some receiver somewhere treats as the
/// end (the SMTP-smuggling class): each closes the session, and nothing is accepted.
#[tokio::test]
async fn smuggling_line_ends_close_the_session() {
    let vectors: [&[u8]; 6] = [
        b"a\r\n\n.\nMAIL FROM:<evil@x>\r\n",
        b"a\r\n.\nMAIL FROM:<evil@x>\r\n",
        b"a\n.\r\nMAIL FROM:<evil@x>\r\n",
        b"a\r.\r\nMAIL FROM:<evil@x>\r\n",
        b"a\r\n.\rMAIL FROM:<evil@x>\r\n",
        b"a\r\n\r.\r\nMAIL FROM:<evil@x>\r\n",
    ];
    for v in vectors {
        let (srv, rec) = plain().await;
        let mut c = Client::connect(srv.addr).await;
        c.hello().await;
        assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 250);
        assert_eq!(c.cmd("RCPT TO:<x@y.example>").await, 250);
        assert_eq!(c.cmd("DATA").await, 354);
        c.send_lossy(v).await;
        c.send_lossy(b"RCPT TO:<x@y.example>\r\nDATA\r\nsmuggled\r\n.\r\n")
            .await;
        let (code, _) = c.reply().await.expect("a reply before the close");
        assert_eq!(code, 554, "vector {:?}", String::from_utf8_lossy(v));
        assert!(c.closed().await);
        assert!(rec.messages().is_empty(), "nothing accepted");
    }
}

#[tokio::test]
async fn bare_lf_in_a_command_closes() {
    let (srv, _) = plain().await;
    let mut c = Client::connect(srv.addr).await;
    assert_eq!(c.code().await, 220);
    c.send(b"EHLO c.example\n").await;
    assert_eq!(c.code().await, 554);
    assert!(c.closed().await);
}

#[tokio::test]
async fn line_limits() {
    let (srv, rec) = plain().await;
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    // 998 octets + CRLF = 1000: allowed.
    let ok = format!("NOOP {}", "x".repeat(993));
    assert_eq!(ok.len(), 998);
    assert_eq!(c.cmd(&ok).await, 250);
    let long = format!("NOOP {}", "x".repeat(994));
    c.send(format!("{long}\r\n").as_bytes()).await;
    assert_eq!(c.code().await, 500);
    assert!(c.closed().await);

    // In DATA too.
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<x@y.example>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    c.send_lossy(&[vec![b'a'; 1200], b"\r\n.\r\n".to_vec()].concat())
        .await;
    assert_eq!(c.code().await, 500);
    assert!(c.closed().await);
    assert!(rec.messages().is_empty());
}

#[tokio::test]
async fn size_is_enforced_before_and_while_streaming() {
    let (srv, rec) = plain().await;
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    assert_eq!(c.cmd("MAIL FROM:<a@b.example> SIZE=10001").await, 552);
    assert_eq!(c.cmd("MAIL FROM:<a@b.example> BODY=BINARYMIME").await, 555);
    assert_eq!(
        c.cmd("MAIL FROM:<a@b.example> SIZE=100").await,
        250,
        "SIZE is a claim"
    );
    assert_eq!(c.cmd("RCPT TO:<x@y.example>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    let line = [vec![b'a'; 98], b"\r\n".to_vec()].concat();
    for _ in 0..101 {
        c.send_lossy(&line).await;
    }
    c.send_lossy(b".\r\n").await;
    assert_eq!(
        c.code().await,
        552,
        "cut off past 10000 bytes, whatever SIZE said"
    );
    assert!(c.closed().await);
    assert!(rec.messages().is_empty());
}

#[tokio::test]
async fn smtputf8_is_needed_for_non_ascii_addresses() {
    let (srv, rec) = plain().await;
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    assert_eq!(c.cmd("MAIL FROM:<jösé@b.example>").await, 553);
    assert_eq!(c.cmd("MAIL FROM:<jösé@b.example> SMTPUTF8").await, 250);
    assert_eq!(c.cmd("RCPT TO:<ünï@y.example>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    c.send("Subject: ünï\r\n\r\nbody\r\n.\r\n".as_bytes()).await;
    assert_eq!(c.code().await, 250);
    assert_eq!(rec.messages()[0].to, ["ünï@y.example"]);
}

#[tokio::test]
async fn recipients_are_capped_at_100() {
    let (srv, _) = plain().await;
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 250);
    for i in 0..100 {
        assert_eq!(c.cmd(&format!("RCPT TO:<r{i}@y.example>")).await, 250);
    }
    assert_eq!(c.cmd("RCPT TO:<r100@y.example>").await, 452);
}

#[tokio::test]
async fn unsupported_commands() {
    let (srv, _) = plain().await;
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    assert_eq!(c.cmd("VRFY root").await, 252);
    assert_eq!(c.cmd("EXPN staff").await, 502);
    assert_eq!(c.cmd("AUTH PLAIN AGFAYg==").await, 502);
    assert_eq!(c.cmd("STARTTLS").await, 502, "no certificate");
    assert_eq!(c.cmd("XYZZY").await, 500);
    assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<x@y.example>").await, 250);
    // The chunk follows the command: answered and closed, never read as commands.
    c.send(b"BDAT 20 LAST\r\nRSET\r\nMAIL FROM:<e@x>\r\n").await;
    assert_eq!(c.code().await, 502);
    assert!(c.closed().await);
}

#[tokio::test]
async fn too_many_errors_drop_the_session() {
    let (srv, _) = plain().await;
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    for _ in 0..9 {
        assert_eq!(c.cmd("XYZZY").await, 500);
    }
    c.send(b"XYZZY\r\n").await;
    assert_eq!(c.code().await, 500);
    assert_eq!(c.code().await, 421);
    assert!(c.closed().await);
}

#[tokio::test]
async fn connections_per_address_are_limited() {
    let rec = Arc::new(Recorder::default());
    let srv = start(cfg(), rec, None, limits(2)).await;
    let mut a = Client::connect(srv.addr).await;
    let mut b = Client::connect(srv.addr).await;
    assert_eq!(a.code().await, 220);
    assert_eq!(b.code().await, 220);
    let mut c = Client::connect(srv.addr).await;
    let (code, text) = c.reply().await.unwrap();
    assert_eq!(code, 421);
    assert!(text.starts_with("4.7.0"), "{text}");
    assert!(c.closed().await);
    // A slot frees when a session ends.
    assert_eq!(a.cmd("QUIT").await, 221);
    assert!(a.closed().await);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut d = Client::connect(srv.addr).await;
    assert_eq!(d.code().await, 220);
}

#[tokio::test]
async fn idle_sessions_time_out() {
    let rec = Arc::new(Recorder::default());
    let mut cfg = cfg();
    cfg.command_timeout = Duration::from_millis(200);
    cfg.data_timeout = Duration::from_millis(200);
    let srv = start(cfg, rec.clone(), None, limits(10)).await;
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    let (code, text) = c.reply().await.unwrap();
    assert_eq!((code, &text[..5]), (421, "4.4.2"));
    assert!(c.closed().await);
    // Stalling inside DATA as well.
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<x@y.example>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(b"half a message\r\n").await;
    assert_eq!(c.code().await, 421);
    assert!(c.closed().await);
    assert!(rec.messages().is_empty());
}

#[tokio::test]
async fn drain_lets_data_finish_and_closes_idle_sessions() {
    let rec = Arc::new(Recorder::default());
    let mut cfg = cfg();
    cfg.drain_grace = Duration::from_millis(500);
    let srv = start(cfg, rec.clone(), None, limits(10)).await;
    let mut idle = Client::connect(srv.addr).await;
    idle.hello().await;
    let mut busy = Client::connect(srv.addr).await;
    busy.hello().await;
    assert_eq!(busy.cmd("MAIL FROM:<a@b.example>").await, 250);
    assert_eq!(busy.cmd("RCPT TO:<x@y.example>").await, 250);
    assert_eq!(busy.cmd("DATA").await, 354);
    busy.send(b"Subject: draining\r\n\r\n").await;
    let mut slow = Client::connect(srv.addr).await;
    slow.hello().await;
    assert_eq!(slow.cmd("MAIL FROM:<a@b.example>").await, 250);
    assert_eq!(slow.cmd("RCPT TO:<x@y.example>").await, 250);
    assert_eq!(slow.cmd("DATA").await, 354);

    srv.stop.send(true).unwrap();
    let (code, text) = idle.reply().await.unwrap();
    assert_eq!((code, &text[..5]), (421, "4.3.2"), "idle: told at once");
    assert!(idle.closed().await);
    // New connections aren't accepted by this process any more.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        TcpStream::connect(srv.addr).await.is_err(),
        "the listener is closed (systemd's socket keeps the backlog in production)"
    );

    busy.send(b"finished in the grace\r\n.\r\n").await;
    assert_eq!(busy.code().await, 250, "DATA in progress is let finish");
    assert_eq!(busy.code().await, 421, "then told to reconnect");
    assert!(busy.closed().await);

    // The slow one never finishes: 421 once the grace is spent.
    let (code, _) = slow.reply().await.unwrap();
    assert_eq!(code, 421);
    assert!(slow.closed().await);
    assert_eq!(rec.messages().len(), 1);
    tokio::time::timeout(Duration::from_secs(10), srv.task)
        .await
        .expect("serve returns after the drain")
        .unwrap();
}

async fn tls_server() -> (common::smtp::Server, Arc<Recorder>, Vec<u8>) {
    let (chain, key, der) = self_signed();
    let tls = TlsSource::new();
    assert!(tls.install_pem(&chain, &key).unwrap());
    assert!(!tls.install_pem(&chain, &key).unwrap(), "same cert: no-op");
    let rec = Arc::new(Recorder::default());
    let mut cfg = cfg();
    cfg.hostname = "mx.test".into();
    (
        start(cfg, rec.clone(), Some(tls), limits(10)).await,
        rec,
        der,
    )
}

#[tokio::test]
async fn starttls_upgrades_and_resets_the_session() {
    let (srv, rec, der) = tls_server().await;
    let mut c = Client::connect(srv.addr).await;
    assert_eq!(c.code().await, 220);
    c.send(b"EHLO c.example\r\n").await;
    let (_, caps) = c.reply().await.unwrap();
    assert!(caps.lines().any(|l| l == "STARTTLS"));
    assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 250);
    assert_eq!(c.cmd("STARTTLS").await, 220);
    let tcp = c.into_inner();
    let name = rustls::pki_types::ServerName::try_from("mx.test").unwrap();
    let tls = tls_connector(der).connect(name, tcp).await.unwrap();
    let mut c = Client::new(tls);
    assert_eq!(
        c.cmd("MAIL FROM:<a@b.example>").await,
        503,
        "state reset: EHLO again"
    );
    c.send(b"EHLO c.example\r\n").await;
    let (_, caps) = c.reply().await.unwrap();
    assert!(!caps.lines().any(|l| l == "STARTTLS"), "not offered twice");
    assert_eq!(c.cmd("STARTTLS").await, 503);
    assert_eq!(c.cmd("MAIL FROM:<a@b.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<x@y.example>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(b"over tls\r\n.\r\n").await;
    assert_eq!(c.code().await, 250);
    assert!(rec.messages()[0].tls);
}

/// Plaintext pipelined after STARTTLS would be read as if it came over TLS (CVE-2011-0411 and
/// its kin): the session is closed instead.
#[tokio::test]
async fn starttls_command_injection_is_refused() {
    let (srv, rec, _) = tls_server().await;
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    c.send(b"STARTTLS\r\nMAIL FROM:<evil@x.example>\r\n").await;
    assert_eq!(c.code().await, 554);
    assert!(c.closed().await);
    assert!(rec.messages().is_empty());
}

#[tokio::test]
async fn a_failed_handshake_ends_the_session() {
    let (srv, _, _) = tls_server().await;
    let mut c = Client::connect(srv.addr).await;
    c.hello().await;
    assert_eq!(c.cmd("STARTTLS").await, 220);
    c.send(b"this is not a ClientHello\r\n").await;
    assert!(c.eof().await);
}

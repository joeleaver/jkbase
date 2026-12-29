//! M3: SMTP submission on the host gateway, end to end over real sockets: a client bound to a
//! chosen loopback address plays a VM (the server sees that address as its source, as it sees a
//! source-guarded VM's), the edge's submission listener, the real server side of the edge
//! protocol, the spool, the worker and a capture backend.

use crate::common;

use common::gateway::*;
use common::*;
use jkbase_control::store::*;
use jkbase_mail::api::{Pool, PoolLimits, SEND_POOL};

/// The app VM submits with no AUTH: queued as its project, normalised by the one strict parser
/// (provider-control and our own fields stripped), and captured as the project's tenant.
#[tokio::test]
async fn an_app_vm_submits_as_its_project() {
    let s = setup().await;
    let mut c = from(APP, s.addr).await;
    assert_eq!(c.code().await, 220);
    c.send(b"EHLO app\r\n").await;
    let (code, caps) = c.reply().await.unwrap();
    assert_eq!(code, 250);
    assert!(caps.contains("AUTH PLAIN"), "{caps}");
    assert!(!caps.contains("STARTTLS"), "{caps}");
    let msg = message(
        "receipts@acme.example",
        "X-SES-TENANT: someone-else\r\nJkbase-Mail-Stream: transactional\r\n",
    );
    let (code, text) = send(&mut c, &msg).await;
    assert_eq!(code, 250, "{text}");
    let send_id = text
        .strip_prefix("2.0.0 queued as ")
        .and_then(|t| t.split_whitespace().next())
        .unwrap_or_else(|| panic!("{text}"))
        .to_string();
    assert_eq!(c.cmd("QUIT").await, 221);

    let rec = send_record(&s.h.store, &send_id);
    assert_eq!(rec.project_id, PROJECT);
    assert_eq!(rec.key_id, GATEWAY_KEY_ID);
    s.edge.worker.tick(now()).await.unwrap();
    assert!(matches!(
        send_record(&s.h.store, &send_id).state,
        SendState::Submitted { .. }
    ));
    let got = s.edge.capture.captured();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].recipients, ["bob@example.org"]);
    let raw = String::from_utf8(got[0].raw.clone()).unwrap();
    let head = raw.split("\r\n\r\n").next().unwrap().to_ascii_lowercase();
    assert!(!head.contains("x-ses-"), "{head}");
    assert!(!head.contains("jkbase-mail-stream"), "{head}");
    assert!(head.contains("message-id: <msg_"), "{head}");
}

/// Only a project's app VM may submit: its DB VM and an address with no allocation are refused
/// before the banner, and closed.
#[tokio::test]
async fn a_db_vm_or_an_unknown_address_is_refused() {
    let s = setup().await;
    for src in [DB, STRANGER] {
        let mut c = from(src, s.addr).await;
        let (code, text) = c.reply().await.unwrap();
        assert_eq!(code, 554, "{src}: {text}");
        assert!(c.eof().await, "{src}: still open");
    }
    // A project that can't send now (here: paused by an admin) is the same.
    s.h.store
        .pause_mail_outbound(PROJECT, None, "test", now())
        .unwrap();
    let mut c = from(APP, s.addr).await;
    assert_eq!(c.code().await, 554);
}

/// `AUTH PLAIN` is optional, but a key given must be the source VM's own project's (D5).
#[tokio::test]
async fn auth_must_be_the_vms_own_key() {
    let s = setup().await;
    let mut c = from(APP, s.addr).await;
    assert_eq!(c.code().await, 220);
    assert_eq!(
        c.cmd(&format!("AUTH PLAIN {}", plain("u", &s.h.secret)))
            .await,
        503,
        "before EHLO"
    );
    assert_eq!(c.cmd("EHLO app").await, 250);
    assert_eq!(
        c.cmd(&format!("AUTH PLAIN {}", plain("u", &s.other_key)))
            .await,
        535
    );
    assert_eq!(
        c.cmd(&format!("AUTH PLAIN {}", plain("u", "jkmk_madeup")))
            .await,
        535
    );
    assert_eq!(
        c.cmd(&format!("AUTH PLAIN {}", plain("u", "hunter2")))
            .await,
        535
    );
    assert_eq!(c.cmd("AUTH PLAIN !!!").await, 501, "not base64");
    assert_eq!(c.cmd("AUTH LOGIN").await, 504);
    // No initial response: an empty challenge, then the response on its own line.
    assert_eq!(c.cmd("AUTH PLAIN").await, 334);
    assert_eq!(c.cmd(&plain("u", &s.h.secret)).await, 235);
    assert_eq!(
        c.cmd(&format!("AUTH PLAIN {}", plain("u", &s.h.secret)))
            .await,
        503,
        "again"
    );
    let (code, text) = send(&mut c, &message("receipts@acme.example", "")).await;
    assert_eq!(code, 250, "{text}");

    // The other tenant's VM, with its own key: fine.
    let mut c = from(OTHER, s.addr).await;
    c.hello().await;
    assert_eq!(
        c.cmd(&format!("AUTH PLAIN {}", plain("u", &s.other_key)))
            .await,
        235
    );
    // And with the harness project's key: refused, in its own VM.
    let mut c = from(OTHER, s.addr).await;
    c.hello().await;
    assert_eq!(
        c.cmd(&format!("AUTH PLAIN {}", plain("u", &s.h.secret)))
            .await,
        535
    );
}

/// The policy gate and the strict parser decide, as they do for the API.
#[tokio::test]
async fn the_gate_and_the_parser_refuse_as_for_the_api() {
    let s = setup().await;
    let mut c = from(APP, s.addr).await;
    c.hello().await;
    // Another project's domain, from this VM.
    let (code, _) = send(&mut c, &message("receipts@other.example", "")).await;
    assert_eq!(code, 550);
    // Two From fields: which one the provider shows would be a guess.
    let two = format!(
        "From: a@acme.example\r\n{}",
        message("receipts@acme.example", "")
    );
    let (code, _) = send(&mut c, &two).await;
    assert_eq!(code, 554);
    // A stream we don't have, and a marketing message without its list.
    // `personal` is a mail VM's, never a header's.
    for stream in ["bulk", "personal"] {
        let header = format!("Jkbase-Mail-Stream: {stream}\r\n");
        let (code, _) = send(&mut c, &message("receipts@acme.example", &header)).await;
        assert_eq!(code, 554, "{stream}");
    }
    let (code, _) = send(
        &mut c,
        &message("receipts@acme.example", "Jkbase-Mail-Stream: marketing\r\n"),
    )
    .await;
    assert_eq!(code / 100, 5);
    let (code, _) = send(
        &mut c,
        &message(
            "receipts@acme.example",
            "Jkbase-Mail-Stream: transactional\r\nJkbase-Mail-Stream: marketing\r\n",
        ),
    )
    .await;
    assert_eq!(code, 554);
    // A malformed recipient is refused at RCPT.
    assert_eq!(c.cmd("MAIL FROM:<app@acme.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<not an address>").await / 100, 5);
    assert!(s.edge.spool.all().await.unwrap().is_empty());
}

/// One VM holds at most `per_vm` sessions; the rest are turned away at accept.
#[tokio::test]
async fn sessions_per_vm_are_bounded() {
    let s = setup_with(2, |_| {}).await;
    let mut held = Vec::new();
    for _ in 0..2 {
        let mut c = from(APP, s.addr).await;
        assert_eq!(c.code().await, 220);
        held.push(c);
    }
    let mut c = from(APP, s.addr).await;
    assert_eq!(c.code().await, 421);
    // Another VM is unaffected.
    let mut c = from(OTHER, s.addr).await;
    assert_eq!(c.code().await, 220);
}

/// Sessions are counted per tenant once named: a tenant at its cap can't open more from any of
/// its projects' VMs, and another tenant still can.
#[tokio::test]
async fn a_tenant_at_its_cap_starves_nobody_else() {
    let s = setup_opts(8, 1, MAX_CONNECTIONS, |_| {}).await;
    let mut first = from(APP, s.addr).await;
    assert_eq!(first.code().await, 220);
    let mut sibling = from(SIBLING, s.addr).await;
    assert_eq!(sibling.code().await, 421, "same tenant, other project");
    let mut other = from(OTHER, s.addr).await;
    assert_eq!(other.code().await, 220, "another tenant");
    assert_eq!(
        first.cmd("EHLO app").await,
        250,
        "the first session is unaffected"
    );
}

/// DATA bytes are charged to the tenant: a message larger than its share is refused, and its
/// session's charge goes back.
#[tokio::test]
async fn data_is_charged_to_the_tenant() {
    let s = setup_with(8, |st| {
        st.sends = Pool::new(PoolLimits {
            client_bytes: 256 << 10,
            ..SEND_POOL
        });
    })
    .await;
    let mut c = from(APP, s.addr).await;
    c.hello().await;
    assert_eq!(c.cmd("MAIL FROM:<app@acme.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<bob@example.org>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    let line = format!("{}\r\n", "x".repeat(900));
    let mut big = message("receipts@acme.example", "");
    while big.len() < 512 << 10 {
        big.push_str(&line);
    }
    c.send_lossy(big.as_bytes()).await;
    c.send_lossy(b".\r\n").await;
    let (code, _) = c.reply().await.unwrap();
    assert_eq!(code, 452);
    assert_eq!(s.edge.state.sends.used(), 0, "charge returned");
}

/// A refused message leaves the session open, and its DATA charge goes back while it is.
#[tokio::test]
async fn a_refused_message_returns_its_charge() {
    let s = setup().await;
    let mut c = from(APP, s.addr).await;
    c.hello().await;
    let (code, _) = send(&mut c, "Subject: no From here\r\n\r\nbody\r\n").await;
    assert_eq!(code, 554);
    assert_eq!(s.edge.state.sends.used(), 0, "charge returned");
    assert_eq!(c.cmd("NOOP").await, 250, "the session is still open");
}

/// A refusal before the banner frees its accept slot at once: with room for one session in all,
/// a refused address held open doesn't keep the next one out.
#[tokio::test]
async fn a_refused_address_does_not_keep_its_slot() {
    let s = setup_opts(1, 32, 1, |_| {}).await;
    // Each refused client keeps its end open, as one holding the slot on purpose would.
    let mut held = Vec::new();
    for src in [STRANGER, DB] {
        let mut c = from(src, s.addr).await;
        assert_eq!(c.code().await, 554, "{src}");
        held.push(c);
    }
    let mut c = from(APP, s.addr).await;
    assert_eq!(c.code().await, 220);
}

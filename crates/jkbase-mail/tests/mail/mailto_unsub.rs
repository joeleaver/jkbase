//! The mailto unsubscribe end to end (design §4(l), RFC 8058) against the REAL server side: a
//! marketing send names `u-{token}@unsub.{suffix}`, the recipient's client mails it to the MX,
//! and the server records the unsubscribe. The MX takes that address only for a token that
//! verifies, never with a tenant's recipients in one transaction, never spools it or checks its
//! sender, and answers `451` (so the sender retries) when the server can't record it.

use crate::common;

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::IntoResponse;
use common::marketing::*;
use common::smtp::{Client, Server, limits, start};
use common::*;
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_inbound::MAX_INBOUND_MESSAGE_BYTES;
use jkbase_common::mail_marketing::{PATH_UNSUB_MAILTO, base32_encode};
use jkbase_control::mail::edge::{EdgeState, edge_router};
use jkbase_control::mail::inbound::{AppOutcome, InboundEdge, InboundHost, inbound_router};
use jkbase_control::store::TenantEventKind;
use jkbase_mail::inbound::InboundHandler;
use jkbase_mail::inbound::auth::{AuthOutcome, AuthWord, Authenticator, Verdict};
use jkbase_mail::inbound::policy::UdsInboundPolicy;
use jkbase_mail::inbound::spool::InboundSpool;
use jkbase_mail::smtp::SmtpConfig;
use jkbase_mail::spool_budget::SpoolBudget;
use tokio::net::TcpStream;
use tokio::sync::Notify;

const MX: &str = "mx.jkbase.test";

/// `p1` takes `support@` on its mail domain; its app answers 200.
struct StubHost;

#[async_trait]
impl InboundHost for StubHost {
    fn live_inbound(&self, project_id: &str) -> Option<MailInboundConfig> {
        (project_id == PROJECT).then(|| MailInboundConfig {
            route: "/_mail".into(),
            recipients: vec!["support".into()],
        })
    }

    async fn post_to_app(
        &self,
        _: &str,
        _: &str,
        _: Vec<(&'static str, String)>,
        _: Bytes,
    ) -> AppOutcome {
        AppOutcome::Status(200)
    }

    fn mx_tls(&self) -> Option<(String, String)> {
        None
    }
}

/// Passes everything, counting the messages it was asked about.
#[derive(Default)]
struct CountingAuth(AtomicUsize);

#[async_trait]
impl Authenticator for CountingAuth {
    async fn check(&self, _: IpAddr, _: &str, _: &str, _: &[u8]) -> AuthOutcome {
        self.0.fetch_add(1, Ordering::SeqCst);
        AuthOutcome {
            results: format!("{MX}; spf=pass"),
            word: AuthWord::Pass,
            verdict: Verdict::Accept,
        }
    }
}

/// The marketing harness plus an MX whose edge socket serves the server's outbound, marketing
/// and inbound routes together, as `jkbase-server` does. `fail_mailto` makes the server answer
/// the mailto route `503`.
struct Mx {
    h: Harness,
    edge: Edge,
    srv: Server,
    auth: Arc<CountingAuth>,
    spool: Arc<InboundSpool>,
    fail_mailto: Arc<AtomicBool>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Mx {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Mx {
    async fn new() -> Mx {
        let h = Harness::new().await;
        marketing_ready(&h);
        let edge = h.edge().await;
        let fail_mailto = Arc::new(AtomicBool::new(false));
        let fail = fail_mailto.clone();
        let state =
            EdgeState::new(h.store.clone(), SUFFIX, Arc::new(Notify::new())).with_mailto(true);
        let inbound = InboundEdge::new(h.store.clone(), Arc::new(StubHost), SUFFIX);
        let router = edge_router(Arc::new(state))
            .merge(inbound_router(Arc::new(inbound)))
            .layer(middleware::from_fn(
                move |req: Request<Body>, next: Next| {
                    let fail = fail.load(Ordering::SeqCst) && req.uri().path() == PATH_UNSUB_MAILTO;
                    async move {
                        if fail {
                            StatusCode::SERVICE_UNAVAILABLE.into_response()
                        } else {
                            next.run(req).await
                        }
                    }
                },
            ));
        let sock = h.dir.path().join("mx-edge.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let budget = SpoolBudget::new(1 << 30);
        let spool = Arc::new(
            InboundSpool::open(h.dir.path().join("inbound"), budget.clone())
                .await
                .unwrap(),
        );
        let auth = Arc::new(CountingAuth::default());
        let handler = Arc::new(InboundHandler::new(
            MX,
            Arc::new(UdsInboundPolicy::new(&sock)),
            auth.clone(),
            spool.clone(),
            budget,
            Arc::new(Notify::new()),
        ));
        let srv = start(
            SmtpConfig::new(MX, MAX_INBOUND_MESSAGE_BYTES),
            handler,
            None,
            limits(10),
        )
        .await;
        Mx {
            h,
            edge,
            srv,
            auth,
            spool,
            fail_mailto,
            server,
        }
    }

    async fn client(&self) -> Client<TcpStream> {
        let mut c = Client::connect(self.srv.addr).await;
        c.hello().await;
        c
    }

    /// A marketing message to `to` on `list`, sent through the worker; the mailto address its
    /// `List-Unsubscribe` names.
    async fn marketing_to(&self, to: &str, list: &str) -> String {
        let (s, code) = send_marketing(&self.edge, &self.h.secret, to, list).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{code}");
        self.edge.worker.tick(now()).await.unwrap();
        mailto_of(&self.edge, to).expect("the message names the mailto address")
    }

    /// Whether a marketing send to `to` on `list` is now refused as unsubscribed.
    async fn unsubscribed(&self, to: &str, list: &str) -> bool {
        send_marketing(&self.edge, &self.h.secret, to, list).await.1 == "unsubscribed"
    }

    fn unsubscribe_events(&self) -> usize {
        let o = self.h.store.get_mail_outbound(PROJECT).unwrap().unwrap();
        self.h
            .store
            .list_tenant_mail_events(&o.mail_id, 0, 1000)
            .unwrap()
            .iter()
            .filter(|e| e.kind == TenantEventKind::Unsubscribed)
            .count()
    }

    /// Nothing went into the tenant spool.
    async fn spool_empty(&self) {
        assert!(
            self.spool.all().await.unwrap().is_empty(),
            "nothing spooled"
        );
    }
}

/// One RCPT; `(code, enhanced code)`.
async fn rcpt(c: &mut Client<TcpStream>, to: &str) -> (u16, String) {
    c.send(format!("RCPT TO:<{to}>\r\n").as_bytes()).await;
    let (code, text) = c.reply().await.unwrap();
    (code, text.split(' ').next().unwrap_or_default().to_string())
}

/// DATA with `message`; the final reply code.
async fn data(c: &mut Client<TcpStream>, message: &str) -> u16 {
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(format!("{message}\r\n.\r\n").as_bytes()).await;
    c.code().await
}

const UNSUB_MAIL: &str = "From: carol@example.org\r\nSubject: unsubscribe\r\n\r\nunsubscribe";

/// Before this path existed the MX answered `550 5.7.1` here (no project owns `unsub.`), so
/// every mailto unsubscribe was lost. Now the mail records it, once, and nothing else happens.
#[tokio::test]
async fn an_emailed_mailto_unsubscribe_is_recorded() {
    let mx = Mx::new().await;
    let mailto = mx.marketing_to("carol@example.org", "news").await;
    assert!(mailto.ends_with(&format!("@{CONFIRM_DOMAIN}")), "{mailto}");
    assert!(!mx.unsubscribed("carol@example.org", "news").await);

    let mut c = mx.client().await;
    assert_eq!(c.cmd("MAIL FROM:<carol@example.org>").await, 250);
    assert_eq!(rcpt(&mut c, &mailto).await.0, 250);
    // The same address again, in another case: the session answers it as a duplicate, so one
    // unsubscribe, not two.
    assert_eq!(rcpt(&mut c, &mailto.to_ascii_uppercase()).await.0, 250);
    assert_eq!(data(&mut c, UNSUB_MAIL).await, 250);

    assert!(mx.unsubscribed("carol@example.org", "news").await);
    assert!(
        !mx.unsubscribed("carol@example.org", "offers").await,
        "that list only"
    );
    assert_eq!(mx.unsubscribe_events(), 1);
    // A client that sends it again changes nothing.
    assert_eq!(c.cmd("MAIL FROM:<>").await, 250);
    assert_eq!(rcpt(&mut c, &mailto).await.0, 250);
    assert_eq!(data(&mut c, UNSUB_MAIL).await, 250);
    assert_eq!(mx.unsubscribe_events(), 1);
    // Its sender isn't checked and it isn't spooled for any tenant.
    assert_eq!(mx.auth.0.load(Ordering::SeqCst), 0);
    mx.spool_empty().await;
}

/// The server can't record it: `451`, so the sender's MTA retries; the retry records it.
#[tokio::test]
async fn a_server_failure_is_451_and_the_retry_records_it() {
    let mx = Mx::new().await;
    let mailto = mx.marketing_to("dave@example.org", "news").await;
    let mut c = mx.client().await;
    mx.fail_mailto.store(true, Ordering::SeqCst);
    assert_eq!(c.cmd("MAIL FROM:<dave@example.org>").await, 250);
    assert_eq!(rcpt(&mut c, &mailto).await.0, 250);
    assert_eq!(data(&mut c, UNSUB_MAIL).await, 451);
    assert!(!mx.unsubscribed("dave@example.org", "news").await);

    mx.fail_mailto.store(false, Ordering::SeqCst);
    assert_eq!(c.cmd("MAIL FROM:<dave@example.org>").await, 250);
    assert_eq!(rcpt(&mut c, &mailto).await.0, 250);
    assert_eq!(data(&mut c, UNSUB_MAIL).await, 250);
    assert!(mx.unsubscribed("dave@example.org", "news").await);
}

/// jkbase's address and a tenant's never share a transaction, whichever comes first: the later
/// RCPT is `452`, which a sender retries in a transaction of its own.
#[tokio::test]
async fn unsubscribe_and_tenant_recipients_dont_mix() {
    let mx = Mx::new().await;
    let mailto = mx.marketing_to("erin@example.org", "news").await;
    let mut c = mx.client().await;
    assert_eq!(c.cmd("MAIL FROM:<erin@example.org>").await, 250);
    assert_eq!(rcpt(&mut c, &format!("support@{HOST}")).await.0, 250);
    assert_eq!(rcpt(&mut c, &mailto).await, (452, "4.5.3".into()));
    assert_eq!(c.cmd("RSET").await, 250);

    assert_eq!(c.cmd("MAIL FROM:<erin@example.org>").await, 250);
    assert_eq!(rcpt(&mut c, &mailto).await.0, 250);
    assert_eq!(
        rcpt(&mut c, &format!("confirm@{CONFIRM_DOMAIN}")).await.0,
        250
    );
    assert_eq!(
        rcpt(&mut c, &format!("support@{HOST}")).await,
        (452, "4.5.3".into())
    );
    assert_eq!(data(&mut c, UNSUB_MAIL).await, 250);
    assert!(mx.unsubscribed("erin@example.org", "news").await);
    mx.spool_empty().await;
}

/// A made-up or altered token, or any other local part under `unsub.`, is refused at RCPT and
/// changes nothing; `confirm@` (auto-replies to jkbase's confirmations) is taken and discarded;
/// a message over 64 KiB to jkbase's address is refused while it streams.
#[tokio::test]
async fn forged_tokens_are_refused_and_confirm_is_discarded() {
    let mx = Mx::new().await;
    let mailto = mx.marketing_to("frank@example.org", "news").await;
    let (local, domain) = mailto.split_once('@').unwrap();
    let made_up = format!("u-{}@{domain}", base32_encode(&[7u8; 24]));
    // Change one character of the MAC (the id still names the real row).
    let mut altered: Vec<u8> = local.as_bytes().to_vec();
    altered[30] = if altered[30] == b'a' { b'b' } else { b'a' };
    let altered = format!("{}@{domain}", String::from_utf8(altered).unwrap());

    let mut c = mx.client().await;
    assert_eq!(c.cmd("MAIL FROM:<mallory@example.net>").await, 250);
    for to in [
        made_up,
        altered,
        format!("postmaster@{domain}"),
        format!("u-short@{domain}"),
    ] {
        assert_eq!(rcpt(&mut c, &to).await, (550, "5.1.1".into()), "{to}");
    }
    assert_eq!(rcpt(&mut c, &format!("confirm@{domain}")).await.0, 250);
    assert_eq!(
        data(&mut c, "Subject: Out of office\r\n\r\naway").await,
        250
    );
    assert!(!mx.unsubscribed("frank@example.org", "news").await);
    assert_eq!(mx.unsubscribe_events(), 0);

    assert_eq!(c.cmd("MAIL FROM:<frank@example.org>").await, 250);
    assert_eq!(rcpt(&mut c, &mailto).await.0, 250);
    let big = format!(
        "Subject: x\r\n\r\n{}",
        format!("{}\r\n", "a".repeat(998)).repeat(70)
    );
    assert_eq!(data(&mut c, &big).await, 552);
    assert!(!mx.unsubscribed("frank@example.org", "news").await);
    assert_eq!(mx.auth.0.load(Ordering::SeqCst), 0);
    mx.spool_empty().await;
}

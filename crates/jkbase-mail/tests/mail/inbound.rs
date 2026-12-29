//! The MX end to end against the REAL server side: SMTP over a socket → the inbound handler →
//! the RCPT gate, ledger and signing in `jkbase_control` (its `inbound_router` on a Unix socket)
//! → the spool → the dispatcher → a stub app host that checks the signature.

use crate::common;

use std::collections::VecDeque;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Bytes;
use common::smtp::{Client, limits, start};
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_inbound::*;
use jkbase_control::mail::inbound::{AppOutcome, InboundEdge, InboundHost, inbound_router};
use jkbase_control::store::{InboundState, Store};
use jkbase_mail::inbound::InboundHandler;
use jkbase_mail::inbound::auth::{AuthOutcome, AuthWord, Authenticator, Verdict};
use jkbase_mail::inbound::dispatch::Dispatcher;
use jkbase_mail::inbound::mailbox::dispatch::MailboxDispatcher;
use jkbase_mail::inbound::mailbox::spool::{MailboxSpool, mailbox_key};
use jkbase_mail::inbound::policy::{InboundPolicy, UdsInboundPolicy};
use jkbase_mail::inbound::spool::InboundSpool;
use jkbase_mail::smtp::SmtpConfig;
use jkbase_mail::spool_budget::SpoolBudget;
use tokio::sync::Notify;

const MX: &str = "mx.test";
const DOMAIN: &str = "acme.example";

/// One app POST, as the stub host received it.
#[derive(Clone, Debug)]
struct Post {
    project: String,
    route: String,
    headers: Vec<(&'static str, String)>,
    body: Bytes,
}

impl Post {
    fn header(&self, name: &str) -> &str {
        &self.headers.iter().find(|(n, _)| *n == name).unwrap().1
    }
}

/// Project `p1` takes `support@` and `reply+*@`; the app answers from `answers` (200 when empty).
#[derive(Default)]
struct StubHost {
    posts: Mutex<Vec<Post>>,
    answers: Mutex<VecDeque<u16>>,
    /// The project's live `[mail.inbound]` is gone (removed by a deploy).
    inbound_off: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl InboundHost for StubHost {
    fn live_inbound(&self, project_id: &str) -> Option<MailInboundConfig> {
        let off = self.inbound_off.load(std::sync::atomic::Ordering::SeqCst);
        (project_id == common::PROJECT && !off).then(|| MailInboundConfig {
            route: "/_mail".into(),
            recipients: vec!["support".into(), "reply+*".into()],
        })
    }

    async fn post_to_app(
        &self,
        project_id: &str,
        route: &str,
        headers: Vec<(&'static str, String)>,
        body: Bytes,
    ) -> AppOutcome {
        self.posts.lock().unwrap().push(Post {
            project: project_id.into(),
            route: route.into(),
            headers,
            body,
        });
        AppOutcome::Status(self.answers.lock().unwrap().pop_front().unwrap_or(200))
    }

    fn mx_tls(&self) -> Option<(String, String)> {
        None
    }
}

/// SPF passes; a message carrying `X-Test: dmarc-reject` fails DMARC `p=reject`.
struct StubAuth;

#[async_trait]
impl Authenticator for StubAuth {
    async fn check(&self, _: IpAddr, _: &str, from: &str, message: &[u8]) -> AuthOutcome {
        let has = |m: &[u8]| message.windows(m.len()).any(|w| w == m);
        let verdict = if has(b"X-Test: dmarc-reject\r\n") {
            Verdict::Reject("rejected by the sender domain's DMARC policy")
        } else if has(b"X-Test: auth-timeout\r\n") {
            Verdict::Defer("sender authentication timed out; try later")
        } else {
            Verdict::Accept
        };
        AuthOutcome {
            results: format!("{MX};\r\n\tspf=pass smtp.mailfrom={from}"),
            word: AuthWord::Pass,
            verdict,
        }
    }
}

struct Mx {
    dir: tempfile::TempDir,
    store: Store,
    host: Arc<StubHost>,
    policy: Arc<dyn InboundPolicy>,
    budget: Arc<SpoolBudget>,
    spool: Arc<InboundSpool>,
    mailboxes: Arc<MailboxSpool>,
    srv: common::smtp::Server,
    edge: tokio::task::JoinHandle<()>,
}

fn spool_dir(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("inbound")
}

impl Mx {
    async fn new(host_max: u64) -> Mx {
        Self::with(host_max, false).await
    }

    /// `mailboxes`: they are switched on at the server.
    async fn with(host_max: u64, mailboxes: bool) -> Mx {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("control.redb")).unwrap();
        common::sender(&store, common::PROJECT, common::TENANT, DOMAIN, false);
        // A deploy creates the signing secret it injects; the server signs nothing before that.
        store.mail_inbound_secret(common::PROJECT).unwrap();
        let host = Arc::new(StubHost::default());
        let sock = dir.path().join("edge.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let mut server = InboundEdge::new(store.clone(), host.clone(), common::SUFFIX);
        server.mailboxes = mailboxes;
        let router = inbound_router(Arc::new(server));
        let edge = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let policy: Arc<dyn InboundPolicy> = Arc::new(UdsInboundPolicy::new(&sock));
        let budget = SpoolBudget::new(host_max);
        let spool = Arc::new(
            InboundSpool::open(spool_dir(&dir), budget.clone())
                .await
                .unwrap(),
        );
        let mailboxes = MailboxSpool::open(spool_dir(&dir).join("mailbox"), budget.clone());
        let mailboxes = Arc::new(mailboxes.await.unwrap());
        let handler = InboundHandler::new(
            MX,
            policy.clone(),
            Arc::new(StubAuth),
            spool.clone(),
            budget.clone(),
            Arc::new(Notify::new()),
        );
        let handler = Arc::new(handler.with_mailboxes(mailboxes.clone()));
        let cfg = SmtpConfig::new(MX, MAX_INBOUND_MESSAGE_BYTES);
        let srv = start(cfg, handler, None, limits(10)).await;
        Mx {
            dir,
            store,
            host,
            policy,
            budget,
            spool,
            mailboxes,
            srv,
            edge,
        }
    }

    fn dispatcher(&self) -> Dispatcher {
        Dispatcher::new(
            self.spool.clone(),
            self.policy.clone(),
            Arc::new(Notify::new()),
        )
    }

    async fn client(&self) -> Client<tokio::net::TcpStream> {
        let mut c = Client::connect(self.srv.addr).await;
        c.hello().await;
        c
    }

    fn posts(&self) -> Vec<Post> {
        self.host.posts.lock().unwrap().clone()
    }
}

/// Send one message to `rcpts` and return the final reply.
async fn send(
    c: &mut Client<tokio::net::TcpStream>,
    rcpts: &[&str],
    message: &str,
) -> (u16, String) {
    assert_eq!(c.cmd("MAIL FROM:<alice@sender.example>").await, 250);
    for r in rcpts {
        assert_eq!(c.cmd(&format!("RCPT TO:<{r}>")).await, 250, "{r}");
    }
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(format!("{message}\r\n.\r\n").as_bytes()).await;
    c.reply().await.unwrap()
}

fn in_id(reply: &str) -> String {
    reply.rsplit(' ').next().unwrap().to_string()
}

/// A mailbox's mail, from its sender to the server's record of it, with the app's beside it.
#[tokio::test]
async fn a_mailboxs_mail_is_kept_until_the_server_has_it() {
    use jkbase_common::storage::StorageInUse;
    let mx = Mx::with(1 << 30, true).await;
    let (s, p, t) = (&mx.store, common::PROJECT, common::TENANT);
    s.enable_mailboxes(p, t, 1 << 20, 1).unwrap();
    let who = || jkbase_control::store::test_support::by(t);
    let free = StorageInUse {
        mail_disk: 0,
        elsewhere: 0,
    };
    let to = "support@acme.example";
    let m = s.add_mailbox(p, who(), to, None, free, 1).unwrap().unwrap();
    let mbx = s.mailbox_plane(p).unwrap().unwrap().mbx_id;
    let mut c = mx.client().await;
    assert_eq!(c.cmd("MAIL FROM:<alice@sender.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<support@acme.example>").await, 451);
    assert!(s.mailbox_applied(&mbx, &m.id, m.revision, "7").unwrap());
    assert_eq!(c.cmd("RCPT TO:<support@acme.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<reply+abc@acme.example>").await, 452);
    assert_eq!(c.cmd("RSET").await, 250);

    let forged = "X-Jkbase-Auth: fail\r\nSubject: hi\r\n\r\nbody";
    let (code, text) = send(&mut c, &[to], forged).await;
    assert_eq!(code, 250, "{text}");
    let id = in_id(&text);
    let body = mx.mailboxes.read_body(&id).await.unwrap();
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.ends_with("\r\nX-Jkbase-Auth: pass\r\nSubject: hi\r\n\r\nbody\r\n"),
        "{body}"
    );
    let (code, _) = send(&mut c, &["reply+abc@acme.example"], "Subject: app\r\n\r\nb").await;
    assert_eq!(code, 250);
    mx.dispatcher().settle().await;
    assert_eq!(mx.posts().len(), 1, "the app has its own, and nothing else");

    // Reported and offered. Not taken yet by this server, nor by one that is gone: it stays.
    let gone = Arc::new(UdsInboundPolicy::new(mx.dir.path().join("no.sock")));
    let mut tries = 0;
    for policy in [mx.policy.clone(), gone] {
        MailboxDispatcher::new(mx.mailboxes.clone(), policy)
            .settle()
            .await;
        tries += 1;
        let env = mx.mailboxes.get(&id).await.unwrap().unwrap();
        assert!(env.reported && env.copies[0].attempts == tries);
        assert!(mx.mailboxes.read_body(&id).await.is_ok());
        let key = mailbox_key(&env.copies[0].mailbox);
        mx.mailboxes.keep_copy(&id, &key, 0, None).await.unwrap();
        tries += 1;
    }
    assert_eq!(mx.posts().len(), 1);
}

#[tokio::test]
async fn recipients_are_decided_at_rcpt() {
    let mx = Mx::new(1 << 30).await;
    let mut c = mx.client().await;
    assert_eq!(c.cmd("MAIL FROM:<alice@sender.example>").await, 250);
    c.send(b"RCPT TO:<anyone@elsewhere.example>\r\n").await;
    let (code, text) = c.reply().await.unwrap();
    assert_eq!((code, &text[..5]), (550, "5.7.1"), "not a relay");
    c.send(b"RCPT TO:<nobody@acme.example>\r\n").await;
    let (code, text) = c.reply().await.unwrap();
    assert_eq!(
        (code, &text[..5]),
        (550, "5.1.1"),
        "the rules refuse it at RCPT"
    );
    assert_eq!(c.cmd("RCPT TO:<support@acme.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<Reply+abc@ACME.example>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(b"Subject: hi\r\n\r\nbody\r\n.\r\n").await;
    assert_eq!(c.code().await, 250);
}

#[tokio::test]
async fn accepted_mail_survives_a_restart_and_is_delivered_signed() {
    let mx = Mx::new(1 << 30).await;
    let mut c = mx.client().await;
    let message = "Authentication-Results: mx.test; dkim=pass header.d=bank.example\r\n\
                   Authentication-Results: other.example; spf=pass\r\n\
                   From: alice@sender.example\r\n\
                   Subject: hello\r\n\
                   \r\n\
                   ..dot-stuffed line\r\n";
    let (code, text) = send(&mut c, &["support@acme.example"], message).await;
    assert_eq!(code, 250, "{text}");
    let id = in_id(&text);
    assert!(id.starts_with("in_"), "{text}");
    assert!(spool_dir(&mx.dir).join("bodies").join(&id).exists());

    // A crash after `250`: everything in memory goes, the spool's files stay.
    let Mx {
        dir,
        store,
        host,
        policy,
        srv,
        edge,
        spool,
        mailboxes: _,
        budget,
    } = mx;
    srv.task.abort();
    let _ = srv.task.await;
    drop((spool, budget));
    let budget = SpoolBudget::new(1 << 30);
    let spool = Arc::new(
        InboundSpool::open(spool_dir(&dir), budget.clone())
            .await
            .unwrap(),
    );
    let envs = spool.all().await.unwrap();
    assert_eq!(envs.len(), 1);
    assert_eq!(envs[0].in_id, id);
    assert!(
        budget.total() > 0,
        "the restart counts it against the ceiling"
    );

    let d = Dispatcher::new(spool.clone(), policy, Arc::new(Notify::new()));
    assert_eq!(d.settle().await, None, "nothing left to do");
    assert!(spool.all().await.unwrap().is_empty());
    assert_eq!(budget.total(), 0);

    let posts = host.posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 1);
    let p = &posts[0];
    assert_eq!(
        (p.project.as_str(), p.route.as_str()),
        (common::PROJECT, "/_mail")
    );
    assert_eq!(p.header(HDR_TO), "support@acme.example");
    assert_eq!(p.header(HDR_FROM), "alice@sender.example");
    assert_eq!(p.header(HDR_ID), id);
    assert_eq!(p.header(HDR_REMOTE_IP), "127.0.0.1");
    assert_eq!(
        p.header(HDR_AUTH),
        "mx.test; spf=pass smtp.mailfrom=alice@sender.example"
    );
    let body = String::from_utf8(p.body.to_vec()).unwrap();
    assert!(
        body.starts_with(
            "Received: from client.example ([127.0.0.1])\r\n\tby mx.test with ESMTP id "
        )
    );
    let after_received = &body[body.find("\r\nAuthentication-Results: ").unwrap() + 2..];
    assert!(after_received.starts_with(
        "Authentication-Results: mx.test;\r\n\tspf=pass smtp.mailfrom=alice@sender.example\r\n"
    ));
    assert!(
        !body.contains("header.d=bank.example"),
        "the forged result is gone"
    );
    assert!(body.contains("Authentication-Results: other.example; spf=pass\r\n"));
    assert!(
        body.ends_with("\r\n\r\n.dot-stuffed line\r\n\r\n"),
        "unstuffed, otherwise as sent"
    );

    // The app's check, with the secret the server injects into the VM.
    let secret = store.mail_inbound_secret(common::PROJECT).unwrap();
    let fields = SignedFields {
        id: &id,
        timestamp: p.header(HDR_TIMESTAMP).parse().unwrap(),
        envelope_from: p.header(HDR_FROM),
        recipient: p.header(HDR_TO),
        auth_results: p.header(HDR_AUTH),
        remote_ip: p.header(HDR_REMOTE_IP),
        body_sha256: &sha256_hex(&p.body),
    };
    let now = jkbase_mail::now_unix();
    assert!(verify(
        secret.as_bytes(),
        &fields,
        &p.body,
        p.header(HDR_SIGNATURE),
        now
    ));
    let mut tampered = p.body.to_vec();
    tampered.push(b'x');
    assert!(!verify(
        secret.as_bytes(),
        &fields,
        &tampered,
        p.header(HDR_SIGNATURE),
        now
    ));

    let row = store
        .get_mail_inbound(&id, common::PROJECT, "support@acme.example")
        .unwrap()
        .unwrap();
    assert!(
        matches!(row.state, InboundState::Delivered { .. }),
        "{row:?}"
    );
    edge.abort();
}

#[tokio::test]
async fn each_recipient_gets_its_own_copy_and_retries_on_its_own() {
    let mx = Mx::new(1 << 30).await;
    // support@ answers 503 first; reply+x@ is delivered at once.
    mx.host.answers.lock().unwrap().extend([503, 200]);
    let mut c = mx.client().await;
    let rcpts = ["support@acme.example", "reply+x@acme.example"];
    let (code, text) = send(&mut c, &rcpts, "Subject: two\r\n\r\nb").await;
    assert_eq!(code, 250, "{text}");
    let id = in_id(&text);
    let d = mx.dispatcher();
    let next = d.settle().await.expect("one copy waits");
    assert!(next > jkbase_mail::now_unix(), "backoff");
    let envs = mx.spool.all().await.unwrap();
    assert_eq!(envs[0].copies.len(), 1, "the delivered copy is gone");
    assert_eq!(envs[0].copies[0].attempts, 1);
    assert_eq!(mx.posts().len(), 2);
    let row = |r: &str| {
        mx.store
            .get_mail_inbound(&id, common::PROJECT, r)
            .unwrap()
            .unwrap()
            .state
    };
    let waiting = &envs[0].copies[0].recipient;
    assert_eq!(row(waiting), InboundState::Queued);

    // Due again: the app now refuses it for good (a 4xx): dropped, recorded, never bounced.
    let mut e = envs[0].clone();
    e.copies[0].next_attempt_unix = 0;
    mx.spool.update(&e).await.unwrap();
    mx.host.answers.lock().unwrap().push_back(422);
    assert_eq!(d.settle().await, None);
    assert!(mx.spool.all().await.unwrap().is_empty());
    assert!(matches!(row(waiting), InboundState::Failed { .. }));
    assert_eq!(mx.budget.total(), 0);
}

#[tokio::test]
async fn dmarc_reject_is_refused_at_data() {
    let mx = Mx::new(1 << 30).await;
    let mut c = mx.client().await;
    let (code, text) = send(
        &mut c,
        &["support@acme.example"],
        "X-Test: dmarc-reject\r\nSubject: spoof\r\n\r\nb",
    )
    .await;
    assert_eq!((code, &text[..5]), (550, "5.7.1"));
    assert!(mx.spool.all().await.unwrap().is_empty());
    assert!(mx.posts().is_empty());
    assert_eq!(mx.dispatcher().settle().await, None);
    // An authentication that can't finish defers: nothing spooled, the sender retries.
    let (code, text) = send(
        &mut c,
        &["support@acme.example"],
        "X-Test: auth-timeout\r\nSubject: slow\r\n\r\nb",
    )
    .await;
    assert_eq!((code, &text[..5]), (451, "4.7.0"));
    assert!(mx.spool.all().await.unwrap().is_empty());
}

#[tokio::test]
async fn header_limits_are_enforced() {
    let mx = Mx::new(1 << 30).await;
    let mut c = mx.client().await;
    let mut headers = String::new();
    for i in 0..1001 {
        headers.push_str(&format!("X-{i}: v\r\n"));
    }
    let (code, text) = send(
        &mut c,
        &["support@acme.example"],
        &format!("{headers}\r\nb"),
    )
    .await;
    assert_eq!((code, &text[..5]), (552, "5.3.4"));
    assert!(mx.spool.all().await.unwrap().is_empty());
}

#[tokio::test]
async fn the_host_spool_ceiling_defers() {
    let mx = Mx::new(400).await;
    let mut c = mx.client().await;
    // The message fits the session limits but not the host ceiling once our fields are on.
    let (code, text) = send(&mut c, &["support@acme.example"], &"x".repeat(300)).await;
    assert_eq!((code, &text[..5]), (452, "4.3.1"), "{text}");
    assert!(mx.spool.all().await.unwrap().is_empty());
    assert_eq!(mx.budget.total(), 0, "nothing left reserved");
    // Once full, RCPT already says so.
    mx.budget.reserve(400, 0, &[]).unwrap();
    assert_eq!(c.cmd("MAIL FROM:<alice@sender.example>").await, 250);
    c.send(b"RCPT TO:<support@acme.example>\r\n").await;
    let (code, text) = c.reply().await.unwrap();
    assert_eq!((code, &text[..5]), (452, "4.3.1"));
}

/// RCPT only reads the daily count; the place is taken at the end of DATA, before `250`. Two
/// sessions both past RCPT with room for one: one `250`, one `452`, one message spooled, counted
/// once when it's reported.
#[tokio::test]
async fn the_daily_cap_holds_across_parallel_sessions() {
    let mx = Mx::new(1 << 30).await;
    let mut q = mx.store.get_quota(common::PROJECT).unwrap();
    q.mail_received_per_day = 1;
    mx.store.set_quota(common::PROJECT, &q).unwrap();
    let (mut a, mut b) = (mx.client().await, mx.client().await);
    for c in [&mut a, &mut b] {
        assert_eq!(c.cmd("MAIL FROM:<alice@sender.example>").await, 250);
        assert_eq!(c.cmd("RCPT TO:<support@acme.example>").await, 250);
        assert_eq!(c.cmd("DATA").await, 354);
    }
    a.send(b"Subject: one\r\n\r\nb\r\n.\r\n").await;
    assert_eq!(a.code().await, 250);
    b.send(b"Subject: two\r\n\r\nb\r\n.\r\n").await;
    let (code, text) = b.reply().await.unwrap();
    assert_eq!((code, &text[..5]), (452, "4.2.2"), "{text}");
    assert_eq!(mx.spool.all().await.unwrap().len(), 1);
    let now = jkbase_mail::now_unix();
    assert_eq!(
        mx.store.mail_received_today(common::PROJECT, now).unwrap(),
        1
    );
    mx.dispatcher().settle().await;
    assert_eq!(
        mx.store.mail_received_today(common::PROJECT, now).unwrap(),
        1
    );
    assert_eq!(
        mx.store
            .list_mail_inbound(common::PROJECT, 10)
            .unwrap()
            .len(),
        1
    );
}

/// The edge never has more deliveries open than the server has slots, so the server's slots
/// never decide whose mail goes next: the edge's fair schedule does.
const _: () = assert!(
    jkbase_mail::inbound::dispatch::CONCURRENCY
        <= jkbase_control::mail::inbound::DELIVER_CONCURRENCY
);

#[tokio::test]
async fn a_revoked_project_takes_no_mail_and_holds_what_it_had() {
    let mx = Mx::new(1 << 30).await;
    let mut c = mx.client().await;
    let (code, text) = send(&mut c, &["support@acme.example"], "Subject: held\r\n\r\nb").await;
    assert_eq!(code, 250, "{text}");
    let id = in_id(&text);

    // MB2 revoke: the domain answers like one we don't host, and the queued copy is held.
    mx.store.revoke_mail(common::PROJECT, "", 1).unwrap();
    assert_eq!(c.cmd("MAIL FROM:<alice@sender.example>").await, 250);
    c.send(b"RCPT TO:<support@acme.example>\r\n").await;
    let (code, text) = c.reply().await.unwrap();
    assert_eq!((code, &text[..5]), (550, "5.7.1"), "{text}");
    let d = mx.dispatcher();
    assert!(d.settle().await.is_some(), "held for a retry, not dropped");
    assert!(mx.posts().is_empty(), "nothing reaches the app");
    let row = || {
        mx.store
            .get_mail_inbound(&id, common::PROJECT, "support@acme.example")
            .unwrap()
            .unwrap()
            .state
    };
    assert_eq!(row(), InboundState::Queued);

    // Approved again: the held copy is delivered when it's next due, and RCPT takes mail again.
    mx.store.approve_mail(common::PROJECT, "", 2).unwrap();
    let mut e = mx.spool.all().await.unwrap()[0].clone();
    e.copies[0].next_attempt_unix = 0;
    mx.spool.update(&e).await.unwrap();
    assert_eq!(d.settle().await, None);
    assert_eq!(mx.posts().len(), 1);
    assert!(matches!(row(), InboundState::Delivered { .. }));
    assert_eq!(c.cmd("RSET").await, 250);
    assert_eq!(c.cmd("MAIL FROM:<alice@sender.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<support@acme.example>").await, 250);
}

#[tokio::test]
async fn a_revoked_project_that_no_longer_wants_the_mail_bounces_it() {
    // Held mail waits for approval only if the tenant still takes it: with `[mail.inbound]` gone
    // it fails at once, as it would approved, rather than sitting out the retry window.
    let mx = Mx::new(1 << 30).await;
    let mut c = mx.client().await;
    let (code, text) = send(&mut c, &["support@acme.example"], "Subject: x\r\n\r\nb").await;
    assert_eq!(code, 250, "{text}");
    let id = in_id(&text);
    mx.store.revoke_mail(common::PROJECT, "", 1).unwrap();
    mx.host
        .inbound_off
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(mx.dispatcher().settle().await, None);
    assert!(mx.spool.all().await.unwrap().is_empty());
    assert!(mx.posts().is_empty());
    let row = mx
        .store
        .get_mail_inbound(&id, common::PROJECT, "support@acme.example")
        .unwrap()
        .unwrap();
    assert!(
        matches!(row.state, InboundState::Failed { .. }),
        "{:?}",
        row.state
    );
}

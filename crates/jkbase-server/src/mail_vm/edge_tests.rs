//! The mail edge's own code against the server's, over the socket between them, with a mail VM that
//! is a fake: a letter from `RCPT` until the VM has it.

use super::*;
use jkbase_common::config::MailInboundConfig;
use jkbase_control::mail::inbound::{AppOutcome, InboundEdge, InboundHost, inbound_router};
use jkbase_mail::inbound::auth::{AuthOutcome, AuthWord, Authenticator, Verdict};
use jkbase_mail::inbound::mailbox::dispatch::MailboxDispatcher;
use jkbase_mail::inbound::mailbox::spool::{MailboxSpool, mailbox_key};
use jkbase_mail::inbound::policy::UdsInboundPolicy;
use jkbase_mail::inbound::{InboundHandler, spool::InboundSpool};
use jkbase_mail::smtp::{Envelope, Handler, Reply, SessionInfo};
use jkbase_mail::spool_budget::SpoolBudget;
use std::sync::atomic::AtomicBool;

struct NoApp;

#[async_trait::async_trait]
impl InboundHost for NoApp {
    fn live_inbound(&self, _: &str) -> Option<MailInboundConfig> {
        None
    }
    async fn post_to_app(
        &self,
        _: &str,
        _: &str,
        _: Vec<(&'static str, String)>,
        _: axum::body::Bytes,
    ) -> AppOutcome {
        panic!("a mailbox's mail is no app's")
    }
    fn mx_tls(&self) -> Option<(String, String)> {
        None
    }
}

struct Failed;

#[async_trait::async_trait]
impl Authenticator for Failed {
    async fn check(&self, _: IpAddr, _: &str, _: &str, _: &[u8]) -> AuthOutcome {
        AuthOutcome {
            results: "mx.test;\r\n\tdmarc=fail".into(),
            word: AuthWord::Fail,
            verdict: Verdict::Accept,
        }
    }
}

#[path = "first_tests.rs"]
mod first;

type Host = dyn MailboxHost;

/// The shop's VM is ill, or it is well.
struct Moody {
    ill: Arc<AtomicBool>,
    when_ill: Arc<Host>,
    when_well: Arc<Host>,
}

#[async_trait::async_trait]
impl MailboxHost for Moody {
    async fn deliver(&self, copy: &ReadyCopy, message: &mut Message, times: Times) -> Tried {
        let ill = self.ill.load(Ordering::SeqCst);
        let host = if ill { &self.when_ill } else { &self.when_well };
        host.deliver(copy, message, times).await
    }

    async fn notify(&self, plane: &MailboxPlane, to: &Mailbox, text: &[u8], times: Times) -> Tried {
        self.when_well.notify(plane, to, text, times).await
    }
}

fn anybody(_: &tokio::net::UnixStream) -> Option<u32> {
    Some(7)
}

const SENDER: &str = "ann@else.example";
const FROM_OUTSIDE: &[u8] =
    b"X-Jkbase-Auth: pass\r\nX-Original-To: x@y.example\r\nSubject: s\r\n\r\nhi\r\n";

struct Edge {
    handler: InboundHandler,
    spool: Arc<MailboxSpool>,
    policy: Arc<UdsInboundPolicy>,
    dispatcher: MailboxDispatcher,
    ill: Arc<AtomicBool>,
}

async fn edge(m: &Mail, when_ill: Says) -> Edge {
    let dir = m.r.dir.path();
    let ill = Arc::new(AtomicBool::new(false));
    let mut server = InboundEdge::new(m.r.store.clone(), Arc::new(NoApp), "m.jkbase.test");
    server.mailboxes = true;
    server.mailbox_host = Some(Arc::new(Moody {
        ill: ill.clone(),
        when_ill: Arc::new(m.by(when_ill, plain)),
        when_well: Arc::new(m.by(WELL, plain)),
    }));
    let sock = dir.join("edge.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let router = inbound_router(Arc::new(server));
    tokio::spawn(crate::mail_edge::serve(listener, 7, router, anybody));

    let policy = Arc::new(UdsInboundPolicy::new(sock));
    let budget = SpoolBudget::new(8 << 20);
    let apps = InboundSpool::open(dir.join("in"), budget.clone()).await;
    let spool = MailboxSpool::open(dir.join("in/mailbox"), budget.clone()).await;
    let spool = Arc::new(spool.unwrap());
    let handler = InboundHandler::new(
        "mx.test",
        policy.clone(),
        Arc::new(Failed),
        Arc::new(apps.unwrap()),
        budget,
        Arc::default(),
    );
    Edge {
        handler: handler.with_mailboxes(spool.clone()),
        dispatcher: MailboxDispatcher::new(spool.clone(), policy.clone()),
        policy,
        spool,
        ill,
    }
}

impl Edge {
    async fn receives(&self, to: &str) -> Reply {
        let info = SessionInfo {
            peer: "192.0.2.7".parse().unwrap(),
            helo: "mail.else.example".into(),
            esmtp: true,
            tls: true,
            authenticated: false,
        };
        let mut env = Envelope {
            from: SENDER.into(),
            smtputf8: false,
            size: 0,
            recipients: Vec::new(),
            charge: None,
        };
        let rcpt = match self.handler.rcpt(&(), &info, &env, to).await {
            Ok(rcpt) => rcpt,
            Err(no) => return no,
        };
        env.recipients.push((to.into(), rcpt));
        let message = FROM_OUTSIDE.to_vec();
        self.handler.data(&mut (), &info, env, message).await
    }

    async fn copies(&self) -> Vec<(String, jkbase_mail::inbound::mailbox::spool::MailboxCopy)> {
        let all = self.spool.all().await.unwrap();
        let copies = all.into_iter().flat_map(|e| {
            let id = e.in_id;
            e.copies.into_iter().map(move |c| (id.clone(), c))
        });
        copies.collect()
    }

    /// As if the edge had started again once the time of everything had come.
    async fn all_due(&mut self) {
        for (id, c) in self.copies().await {
            let key = mailbox_key(&c.mailbox);
            self.spool.keep_copy(&id, &key, 0, None).await.unwrap();
        }
        self.dispatcher = MailboxDispatcher::new(self.spool.clone(), self.policy.clone());
    }
}

#[tokio::test]
async fn a_letter_from_outside_arrives_once_and_waits_while_its_vm_is_ill() {
    // It takes the letter and then has no room on its disk.
    let ill: Says = &[
        "220 hi\r\n",
        "250 hi\r\n",
        "250 ok\r\n",
        "250 ok\r\n",
        "354 go\r\n",
        "452 full\r\n",
    ];
    let m = mail().await;
    let mut e = edge(&m, ill).await;
    let nobody = e.receives("nobody@shop.example").await;
    assert_eq!(nobody.code, 550, "{nobody:?}");

    // Well: delivered, once, however often the edge looks.
    let taken = e.receives("jo+news@shop.example").await;
    assert_eq!(taken.code, 250, "{taken:?}");
    assert_eq!(e.copies().await.len(), 1);
    for _ in 0..2 {
        e.dispatcher.settle().await;
        assert!(e.copies().await.is_empty());
    }
    let letters = m.letters();
    assert_eq!(letters.len(), 1);
    let (_, letter) = letters[0].split_once("DATA\r\n").unwrap();
    assert!(letters[0].contains("RCPT TO:<jo@shop.example>"));
    let sent_to = format!("{HDR_SENT_TO}: jo+news@shop.example\r\n");
    assert!(letter.starts_with(&sent_to) && letter.matches(HDR_SENT_TO).count() == 1);
    assert!(letter.contains("X-Jkbase-Auth: fail\r\n") && !letter.contains("pass"));

    // Ill: held on both sides, offered again, and gone once it is delivered.
    e.ill.store(true, Ordering::SeqCst);
    assert_eq!(e.receives("jo@shop.example").await.code, 250);
    for tries in 1..=2 {
        e.dispatcher.settle().await;
        let copies = e.copies().await;
        assert_eq!(copies.len(), 1);
        assert!(copies[0].1.attempts >= tries && !copies[0].1.set_aside);
        let t = m.target("shop", "jo");
        let row = m.r.store.mailbox_copy(&t, &copies[0].0).unwrap().unwrap();
        let state = format!("{:?}", row.state);
        assert!(state.contains("Failed"), "{state}");
        assert_eq!(m.letters().len(), 1 + tries as usize);
        e.dispatcher.settle().await;
        assert_eq!(m.letters().len(), 1 + tries as usize, "not before its time");
        e.all_due().await;
    }
    e.ill.store(false, Ordering::SeqCst);
    e.dispatcher.settle().await;
    assert!(e.copies().await.is_empty());
    let letters = m.letters();
    let body = |n: usize| letters[n].split_once("DATA\r\n").unwrap().1;
    assert!(letters.len() == 4 && body(1) == body(3), "the same letter");
}

/// Its VM is down for longer than any wait grows. The letter goes within a minute of its being back,
/// whereas one that the VM had something against waits its hour.
#[tokio::test]
async fn a_letter_goes_soon_after_its_vm_is_back() {
    const NOBODY: Says = &["421 not now\r\n"];
    let m = mail().await;
    let mut e = edge(&m, NOBODY).await;
    e.ill.store(true, Ordering::SeqCst);
    assert_eq!(e.receives("jo@shop.example").await.code, 250);
    for tries in 1..=8 {
        let before = unix_now();
        e.dispatcher.settle().await;
        assert_eq!(m.letters().len(), tries, "asked each time");
        let copies = e.copies().await;
        // `all_due` counts one each time; the tries themselves don't.
        assert_eq!(copies[0].1.attempts as usize, tries - 1);
        assert!(copies[0].1.next_attempt_unix <= before + 65);
        for (id, c) in e.copies().await {
            let row = m.r.store.mailbox_copy(&c.mailbox, &id).unwrap().unwrap();
            assert!(
                format!("{:?}", row.state).contains("Failed"),
                "a probe is due"
            );
        }
        e.all_due().await;
    }
    e.ill.store(false, Ordering::SeqCst);
    e.dispatcher.settle().await;
    assert!(e.copies().await.is_empty());
}

/// Its bytes are wrong in a way that no VM gets to see: a line that can't be sent, or a VM that says no
/// before it has them. The edge hears that they are wrong all the same.
#[tokio::test]
async fn a_damaged_letter_is_found_out_whatever_ends_the_try() {
    const LATER: Says = &["220 hi\r\n", "250 hi\r\n", "250 ok\r\n", "451 no\r\n"];
    const NOBODY: Says = &["421 not now\r\n"];
    for (says, with) in [(WELL, b'\n'), (LATER, b'x'), (NOBODY, b'x')] {
        let m = mail().await;
        let e = edge(&m, says).await;
        e.ill.store(true, Ordering::SeqCst);
        assert_eq!(e.receives("jo@shop.example").await.code, 250);
        let copies = e.copies().await;
        let id = &copies[0].0;
        let file = m.r.dir.path().join("in/mailbox/bodies").join(id);
        let mut bytes = std::fs::read(&file).unwrap();
        let end = bytes.len() - 3;
        bytes[end] = with;
        std::fs::write(&file, bytes).unwrap();
        e.dispatcher.settle().await;
        let env = e.spool.get(id).await.unwrap().unwrap();
        assert!(env.body_damage.is_some(), "{says:?}");
        assert!(
            m.letters()
                .iter()
                .all(|heard| !heard.ends_with("\r\n.\r\n"))
        );
    }
}

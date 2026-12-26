//! Letters: what a project's mail VM submits, end to end over real sockets against the real server
//! side. The VM's address and role say who writes, one submission carries every recipient, and
//! apps' mail is neither changed nor held up.

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;

use async_trait::async_trait;
use common::events::Flaky;
use common::gateway::*;
use common::smtp::Client;
use common::*;
use jkbase_common::mail_edge::*;
use jkbase_control::store::*;
use jkbase_mail::api::{ApiState, Pool, PoolLimits};
use jkbase_mail::backend::capture::Fail;
use jkbase_mail::backend::{DeliveryBackend, Submission, SubmitError};
use jkbase_mail::worker::{BACKOFF_BASE_SECS, HORIZON_SECS, Worker};
use tokio::net::TcpStream;
use tokio::sync::Notify;

/// The mail VMs of the harness project and of another tenant's.
const MAIL: &str = "127.0.0.8";
const OTHER_MAIL: &str = "127.0.0.9";
const JO: &str = "jo@acme.example";
const EVE: &str = "eve@other.example";

async fn mailboxes() -> Setup {
    mailboxes_with(|_| {}).await
}

async fn mailboxes_with(tune: impl FnOnce(&mut ApiState)) -> Setup {
    let s = setup_with(8, tune).await;
    test_support::mailbox(&s.h.store, PROJECT, TENANT, JO, now());
    test_support::mailbox(&s.h.store, "p3", "t2", EVE, now());
    alloc(&s.h.store, &format!("{PROJECT}.mail"), MAIL);
    alloc(&s.h.store, "p3.mail", OTHER_MAIL);
    s
}

async fn connect(s: &Setup, ip: &str) -> Client<TcpStream> {
    let mut c = from(ip, s.addr).await;
    c.hello().await;
    c
}

/// One transaction; the final reply.
async fn write(c: &mut Client<TcpStream>, from: &str, to: &[&str], msg: &str) -> (u16, String) {
    assert_eq!(c.cmd(&format!("MAIL FROM:<{from}>")).await, 250);
    for t in to {
        assert_eq!(c.cmd(&format!("RCPT TO:<{t}>")).await, 250);
    }
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(format!("{msg}.\r\n").as_bytes()).await;
    c.reply().await.expect("closed")
}

fn queued((code, text): (u16, String)) -> String {
    assert_eq!(code, 250, "{text}");
    let id = text.strip_prefix("2.0.0 queued as ").unwrap();
    id.split_whitespace().next().unwrap().to_string()
}

/// A letter from jo to `to`, queued.
async fn letter(s: &Setup, to: &[&str]) -> String {
    let mut c = connect(s, MAIL).await;
    queued(write(&mut c, JO, to, &message(JO, "")).await)
}

/// Everybody a letter is for gets it in one submission, under one id, and it goes on the
/// `personal` stream whatever its own headers say.
#[tokio::test]
async fn a_letter_to_several_people_is_one_submission() {
    let s = mailboxes().await;
    let mut c = connect(&s, MAIL).await;
    let msg = message(
        JO,
        "Jkbase-Mail-Stream: marketing\r\nJkbase-Mail-List: news\r\n",
    );
    let to = ["Ann@Example.org", "bob@example.org", "cat@example.net"];
    let id = queued(write(&mut c, JO, &to, &msg).await);
    let rec = send_record(&s.h.store, &id);
    assert_eq!(
        (rec.project_id.as_str(), rec.stream),
        (PROJECT, Stream::Personal)
    );

    assert_eq!(s.edge.worker.tick(now()).await.unwrap().settled, 0);
    assert!(s.edge.capture.captured().is_empty(), "not the apps' worker");
    assert_eq!(s.edge.letters.tick(now()).await.unwrap().settled, 1);
    let got = s.edge.capture.captured();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].recipients, to);
    assert!(got[0].provider_tenant.ends_with("-ps"), "{got:?}");
    let raw = String::from_utf8(got[0].raw.clone()).unwrap();
    assert!(!raw.to_ascii_lowercase().contains("jkbase-mail"), "{raw}");
    let rec = send_record(&s.h.store, &id);
    assert!(matches!(rec.state, SendState::Submitted { .. }), "{rec:?}");
    assert_eq!(rec.sent.len(), 3);
    assert!(rec.sent.values().all(|p| *p == got[0].provider_id));
    assert!(s.edge.spool.all().await.unwrap().is_empty());
}

/// The mail VM is its own project's, and writes only as its mailboxes; what it claims is no help.
#[tokio::test]
async fn a_mail_vm_writes_only_as_its_own_mailboxes() {
    let s = mailboxes().await;
    let mut c = connect(&s, MAIL).await;
    for (mail_from, header) in [
        (EVE, EVE),
        (JO, EVE),
        (EVE, JO),
        ("no@acme.example", "no@acme.example"),
        ("receipts@sibling.example", "receipts@sibling.example"),
    ] {
        let r = write(&mut c, mail_from, &["x@example.org"], &message(header, "")).await;
        assert_eq!(r.0, 550, "{mail_from} {header}: {}", r.1);
    }
    assert_eq!(c.cmd("MAIL FROM:<>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<x@example.org>").await, 550);
    assert_eq!(c.cmd("RSET").await, 250);
    // Not even its own project's key is any use to it.
    let auth = format!("AUTH PLAIN {}", plain("x", &s.h.secret));
    assert_eq!(c.cmd(&auth).await, 535);

    let mut other = connect(&s, OTHER_MAIL).await;
    let r = write(&mut other, JO, &["x@example.org"], &message(JO, "")).await;
    assert_eq!(r.0, 550, "{}", r.1);
    queued(write(&mut other, EVE, &["x@example.org"], &message(EVE, "")).await);
    assert_eq!(s.edge.spool.all().await.unwrap().len(), 1);
}

/// An app VM can't pass for a mail VM: its mail stays the app's, whoever it's from.
#[tokio::test]
async fn an_app_vm_sends_no_letters() {
    let s = mailboxes().await;
    let mut c = connect(&s, APP).await;
    let msg = message(JO, "Jkbase-Mail-Stream: personal\r\n");
    let (code, text) = write(&mut c, JO, &["x@example.org"], &msg).await;
    assert_eq!(code, 554, "{text}");
    let id = queued(write(&mut c, JO, &["x@example.org"], &message(JO, "")).await);
    assert_eq!(send_record(&s.h.store, &id).stream, Stream::Transactional);
    assert_eq!(s.edge.letters.tick(now()).await.unwrap().settled, 0);
    assert_eq!(s.edge.worker.tick(now()).await.unwrap().settled, 1);
}

/// While the project may not send, the mail server hears that it should try again, not that its
/// letters are undeliverable.
#[tokio::test]
async fn a_pause_keeps_letters_waiting() {
    let s = mailboxes().await;
    let store = &s.h.store;
    let waiting = letter(&s, &["x@example.org"]).await;
    store.pause_mail_outbound(PROJECT, None, "", now()).unwrap();
    let mut c = connect(&s, MAIL).await;
    let r = write(&mut c, JO, &["x@example.org"], &message(JO, "")).await;
    assert_eq!(r.0, 451, "{}", r.1);
    assert_eq!(from(APP, s.addr).await.code().await, 554, "an app is told");
    assert_eq!(s.edge.letters.tick(now()).await.unwrap().deferred, 1);
    assert!(s.edge.capture.captured().is_empty());
    store.unpause_mail_outbound(PROJECT, None, now()).unwrap();
    let later = now() + 600;
    assert_eq!(s.edge.letters.tick(later).await.unwrap().settled, 1);
    let rec = send_record(store, &waiting);
    assert!(matches!(rec.state, SendState::Submitted { .. }));
}

/// The provider loses an address's domain for a while, though it has the one above it: new letters
/// wait at the mail server and accepted ones here, and all of them go in the end.
#[tokio::test]
async fn a_domain_the_provider_lost_keeps_letters_waiting() {
    let s = mailboxes().await;
    let store = &s.h.store;
    let (domain, mia) = ("sub.acme.example", "mia@sub.acme.example");
    test_support::mail_sender(store, PROJECT, TENANT, domain, true, now());
    test_support::mailbox(store, PROJECT, TENANT, mia, now());
    let mail_id = store.get_mail_outbound(PROJECT).unwrap().unwrap().mail_id;
    let had = store.get_mail_provisioned(&mail_id).unwrap().unwrap();
    let mut c = connect(&s, MAIL).await;
    let to = ["x@example.org"];
    let id = queued(write(&mut c, mia, &to, &message(mia, "")).await);

    let mut lost = had.clone();
    lost.identities.remove(domain).unwrap();
    assert!(lost.identities.contains_key("acme.example"));
    store.put_mail_provisioned(&lost).unwrap();
    let r = write(&mut c, mia, &to, &message(mia, "")).await;
    assert_eq!(r.0, 451, "{}", r.1);
    assert_eq!(s.edge.letters.tick(now()).await.unwrap().deferred, 1);
    assert_eq!(send_record(store, &id).state, SendState::Authorized);

    store.put_mail_provisioned(&had).unwrap();
    let later = now() + 600;
    assert_eq!(s.edge.letters.tick(later).await.unwrap().settled, 1);
    assert_eq!(s.edge.capture.captured().len(), 1);
}

/// A letter that can never go once accepted leaves its writer's record with the reason.
#[tokio::test]
async fn a_letter_stopped_for_good_says_why() {
    let s = mailboxes().await;
    let id = letter(&s, &["x@example.org"]).await;
    s.h.store.revoke_mail(PROJECT, "", now()).unwrap();
    assert_eq!(s.edge.letters.tick(now()).await.unwrap().settled, 1);
    assert!(s.edge.capture.captured().is_empty());
    match send_record(&s.h.store, &id).state {
        SendState::Failed { reason, .. } => assert!(reason.contains("not approved"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// A letter may be 25 MiB; an app's message is told what it always was.
#[tokio::test]
async fn a_letter_may_be_larger_than_an_apps_message() {
    let s = mailboxes().await;
    let mut app = from(APP, s.addr).await;
    assert_eq!(app.code().await, 220);
    app.send(b"EHLO x\r\n").await;
    let caps = app.reply().await.unwrap().1;
    assert!(
        caps.contains(&format!("SIZE {MAX_MESSAGE_BYTES}")),
        "{caps}"
    );
    let big = format!("MAIL FROM:<{JO}> SIZE={}", MAX_MESSAGE_BYTES + 1);
    assert_eq!(app.cmd(&big).await, 552);

    let mut c = from(MAIL, s.addr).await;
    assert_eq!(c.code().await, 220);
    c.send(b"EHLO x\r\n").await;
    let caps = c.reply().await.unwrap().1;
    let max = MAX_PERSONAL_MESSAGE_BYTES;
    assert!(caps.contains(&format!("SIZE {max}")), "{caps}");
    let over = format!("MAIL FROM:<{JO}> SIZE={}", max + 1);
    assert_eq!(c.cmd(&over).await, 552);
    let mut msg = message(JO, "");
    let line = format!("{}\r\n", "x".repeat(76));
    // Room for the fields the edge adds.
    msg.push_str(&line.repeat((max as usize - msg.len() - 1024) / line.len()));
    let id = queued(write(&mut c, JO, &["x@example.org"], &msg).await);
    assert!(send_record(&s.h.store, &id).size > max - 2048);
    msg.push_str(&line.repeat(20));
    let r = write(&mut c, JO, &["x@example.org"], &msg).await;
    assert_eq!(r.0, 552, "{}", r.1);
}

/// Letters and apps' mail are read in rooms of their own: either full, the other isn't.
#[tokio::test]
async fn letters_and_app_mail_do_not_share_a_pool() {
    let one = PoolLimits {
        client_requests: 1,
        ..jkbase_mail::api::LETTER_POOL
    };
    let s = mailboxes_with(|st| {
        st.sends = Pool::new(one);
        st.letters = Pool::new(one);
    })
    .await;
    let begin = format!("MAIL FROM:<{JO}>");
    // A transaction open holds its project's one place.
    let mut held = connect(&s, MAIL).await;
    assert_eq!(held.cmd(&begin).await, 250);
    assert_eq!(connect(&s, MAIL).await.cmd(&begin).await, 451);
    let mut app = connect(&s, APP).await;
    assert_eq!(app.cmd(&begin).await, 250);
    assert_eq!(connect(&s, APP).await.cmd(&begin).await, 451);
    let mut other = connect(&s, OTHER_MAIL).await;
    assert_eq!(other.cmd(&format!("MAIL FROM:<{EVE}>")).await, 250);
}

/// Holds every letter's upload until told, and takes app mail at once.
struct SlowLetters {
    started: Notify,
    go: Notify,
}

#[async_trait]
impl DeliveryBackend for SlowLetters {
    async fn submit(&self, m: &Submission<'_>) -> Result<String, SubmitError> {
        if m.provider_tenant.ends_with("-ps") {
            self.started.notify_one();
            self.go.notified().await;
        }
        Ok(format!("id-{}", m.msg_id))
    }
}

/// App mail goes out while a letter is still uploading.
#[tokio::test]
async fn a_slow_letter_holds_up_no_app_mail() {
    let s = mailboxes().await;
    let slow = Arc::new(SlowLetters {
        started: Notify::new(),
        go: Notify::new(),
    });
    letter(&s, &["x@example.org"]).await;
    let mut app = connect(&s, APP).await;
    let id = queued(write(&mut app, JO, &["x@example.org"], &message(JO, "")).await);
    let (spool, policy) = (&s.edge.spool, &s.h.policy);
    let letters = Worker::letters(spool.clone(), policy.clone(), slow.clone());
    let uploading = tokio::spawn(async move { letters.tick(now()).await.unwrap() });
    slow.started.notified().await;
    let apps = Worker::new(spool.clone(), policy.clone(), slow.clone());
    assert_eq!(apps.tick(now()).await.unwrap().settled, 1);
    let rec = send_record(&s.h.store, &id);
    assert!(matches!(rec.state, SendState::Submitted { .. }));
    assert!(!uploading.is_finished());
    slow.go.notify_one();
    assert_eq!(uploading.await.unwrap().settled, 1);
}

/// An accepted letter wakes the worker that sends it.
#[tokio::test]
async fn a_letter_wakes_its_own_worker() {
    let s = mailboxes().await;
    letter(&s, &["x@example.org"]).await;
    let woken = |w: &Worker| {
        let wake = w.wake_handle();
        async move {
            tokio::select! {
                biased;
                _ = wake.notified() => true,
                _ = std::future::ready(()) => false,
            }
        }
    };
    assert!(woken(&s.edge.letters).await);
    assert!(!woken(&s.edge.worker).await);
}

/// One project's full queue: every project's next letter goes in the same round.
#[tokio::test]
async fn a_round_serves_every_project() {
    let s = mailboxes().await;
    let ids = [
        letter(&s, &["x@example.org"]).await,
        letter(&s, &["x@example.org"]).await,
    ];
    let mut other = connect(&s, OTHER_MAIL).await;
    let id = queued(write(&mut other, EVE, &["x@example.org"], &message(EVE, "")).await);
    let stats = s.edge.letters.tick(now()).await.unwrap();
    assert_eq!((stats.settled, stats.unfinished), (2, 1));
    let sent = |id: &str| {
        matches!(
            send_record(&s.h.store, id).state,
            SendState::Submitted { .. }
        )
    };
    assert!(sent(&id));
    assert_eq!(ids.iter().filter(|i| sent(i)).count(), 1);
    let stats = s.edge.letters.tick(now()).await.unwrap();
    assert_eq!((stats.settled, stats.unfinished), (1, 0));
}

/// A failure is the whole letter's: tried again for everybody, or over for everybody.
#[tokio::test]
async fn a_letter_fails_and_retries_as_one() {
    let s = mailboxes().await;
    let to = ["ann@example.org", "bob@example.org"];
    let id = letter(&s, &to).await;
    s.edge.capture.fail_next(1, Fail::Temporary);
    let t = now();
    assert_eq!(s.edge.letters.tick(t).await.unwrap().deferred, 1);
    let later = t + 2 * BACKOFF_BASE_SECS;
    assert_eq!(s.edge.letters.tick(later).await.unwrap().settled, 1);
    let got = s.edge.capture.captured();
    assert_eq!(
        (got.len(), &got[0].recipients[..]),
        (1, &to.map(String::from)[..])
    );
    assert_eq!(send_record(&s.h.store, &id).sent.len(), 2);

    let refused = letter(&s, &to).await;
    s.edge.capture.fail_next(1, Fail::Permanent);
    assert_eq!(s.edge.letters.tick(now()).await.unwrap().settled, 1);
    let expired = letter(&s, &to).await;
    let end = now() + HORIZON_SECS;
    assert_eq!(s.edge.letters.tick(end).await.unwrap().settled, 1);
    assert_eq!(s.edge.capture.captured().len(), 1);
    for id in [refused, expired] {
        let rec = send_record(&s.h.store, &id);
        assert!(matches!(rec.state, SendState::Failed { .. }), "{rec:?}");
    }
}

/// Three letters to `a@example.org`, gone out.
async fn sent_thrice(s: &Setup) {
    for _ in 0..3 {
        letter(s, &["a@example.org"]).await;
        s.edge.letters.tick(now()).await.unwrap();
    }
}

/// Everything sent so far bounces for `a@example.org`: three refuse it from here on.
async fn all_bounce(s: &Setup) {
    for (i, sent) in s.edge.capture.captured().iter().enumerate() {
        let bounce = serde_json::json!({"eventType": "Bounce",
            "mail": {"messageId": sent.provider_id, "timestamp": "2026-12-15T10:00:00.000Z"},
            "bounce": {"bounceType": "Permanent", "timestamp": "2026-12-15T10:00:00.000Z",
                "bouncedRecipients": [{"emailAddress": "a@example.org"}]}});
        let event = sns_notification(&format!("n{i}"), &bounce);
        s.edge.deliver_event(event).await;
    }
}

/// Whoever a letter can't go to is refused alone, however many they are, and everybody else gets
/// it. Another project, and the project's own app, hear nothing of it.
#[tokio::test]
async fn one_refused_recipient_leaves_the_others_their_letter() {
    let s = mailboxes().await;
    sent_thrice(&s).await;
    all_bounce(&s).await;
    let mut c = connect(&s, MAIL).await;
    assert_eq!(c.cmd(&format!("MAIL FROM:<{JO}>")).await, 250);
    assert_eq!(c.cmd("RCPT TO:<bob@example.org>").await, 250);
    for _ in 0..12 {
        assert_eq!(c.cmd("RCPT TO:<A@Example.org>").await, 550);
    }
    assert_eq!(c.cmd("RCPT TO:<cat@example.org>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(format!("{}.\r\n", message(JO, "")).as_bytes()).await;
    queued(c.reply().await.expect("closed"));
    s.edge.letters.tick(now()).await.unwrap();
    let got = s.edge.capture.captured();
    assert_eq!(got[3].recipients, ["bob@example.org", "cat@example.org"]);

    for (ip, from) in [(OTHER_MAIL, EVE), (APP, JO)] {
        let mut c = connect(&s, ip).await;
        queued(write(&mut c, from, &["a@example.org"], &message(from, "")).await);
    }
}

/// No answer about somebody: that one is tried again later, and the others get their letter now.
#[tokio::test]
async fn no_answer_about_a_recipient_is_no_refusal() {
    let mut flaky = None;
    let s = mailboxes_with(|st| {
        let f = Flaky::new(st.policy.clone(), false, None);
        *f.silent_on.lock().unwrap() = Some("ann@example.org".into());
        st.policy = f.clone();
        flaky = Some(f);
    })
    .await;
    let mut c = connect(&s, MAIL).await;
    assert_eq!(c.cmd(&format!("MAIL FROM:<{JO}>")).await, 250);
    assert_eq!(c.cmd("RCPT TO:<ann@example.org>").await, 451);
    assert_eq!(c.cmd("RCPT TO:<bob@example.org>").await, 250);
    assert_eq!(c.cmd("RSET").await, 250);
    // An app's recipients are not asked about.
    let mut app = connect(&s, APP).await;
    queued(write(&mut app, JO, &["ann@example.org"], &message(JO, "")).await);
    *flaky.unwrap().silent_on.lock().unwrap() = None;
    let to = ["ann@example.org", "bob@example.org"];
    queued(write(&mut c, JO, &to, &message(JO, "")).await);
}

/// Somebody whose address has bounced too often since is left off; the others still get the letter.
#[tokio::test]
async fn a_recipient_refused_since_is_left_off() {
    let s = mailboxes().await;
    sent_thrice(&s).await;
    let id = letter(&s, &["a@example.org", "bob@example.org"]).await;
    all_bounce(&s).await;
    assert_eq!(s.edge.letters.tick(now()).await.unwrap().settled, 1);
    assert_eq!(s.edge.capture.captured()[3].recipients, ["bob@example.org"]);
    let rec = send_record(&s.h.store, &id);
    assert_eq!(rec.sent.keys().collect::<Vec<_>>(), ["bob@example.org"]);
}

/// The provider lost a domain's verification: its letters wait, and an app hears of it at once, as
/// ever.
#[tokio::test]
async fn an_unverified_sender_keeps_letters_but_not_app_mail() {
    let s = mailboxes().await;
    let id = letter(&s, &["x@example.org"]).await;
    s.edge.capture.fail_next(1, Fail::NotVerified);
    let t = now();
    assert_eq!(s.edge.letters.tick(t).await.unwrap().deferred, 1);
    assert_eq!(send_record(&s.h.store, &id).state, SendState::Authorized);
    let later = t + 2 * BACKOFF_BASE_SECS;
    assert_eq!(s.edge.letters.tick(later).await.unwrap().settled, 1);
    assert_eq!(s.edge.capture.captured().len(), 1);

    let mut app = connect(&s, APP).await;
    let id = queued(write(&mut app, JO, &["x@example.org"], &message(JO, "")).await);
    s.edge.capture.fail_next(1, Fail::NotVerified);
    assert_eq!(s.edge.worker.tick(now()).await.unwrap().settled, 1);
    let rec = send_record(&s.h.store, &id);
    assert!(matches!(rec.state, SendState::Failed { .. }), "{rec:?}");
}

/// The id is on disk before the server hears of it: a letter whose report failed, or that a crash
/// cut off there, is reported again and never sent again.
#[tokio::test]
async fn a_submitted_letter_is_never_sent_twice() {
    let s = mailboxes().await;
    let to = ["ann@example.org", "bob@example.org"];
    for crash in [false, true] {
        let id = letter(&s, &to).await;
        let before = s.edge.capture.captured().len();
        let deaf = Flaky::new(s.h.policy.clone(), !crash, None);
        deaf.hangs.store(crash, SeqCst);
        let w = Worker::letters(s.edge.spool.clone(), deaf.clone(), s.edge.capture.clone());
        let tick = tokio::spawn(async move { w.tick(now()).await.unwrap() });
        if crash {
            deaf.reporting.notified().await;
            tick.abort();
            assert!(tick.await.unwrap_err().is_cancelled());
        } else {
            assert_eq!(tick.await.unwrap().deferred, 1);
        }
        assert!(send_record(&s.h.store, &id).sent.is_empty());
        assert_eq!(s.edge.letters.tick(now() + 60).await.unwrap().settled, 1);
        assert_eq!(s.edge.capture.captured().len(), before + 1);
        assert_eq!(send_record(&s.h.store, &id).sent.len(), 2);
    }
}

/// The server restarted between a letter's ticket and its question, so it knows no such ticket:
/// the letter waits.
#[tokio::test]
async fn a_lost_ticket_keeps_the_letter_waiting() {
    let s = mailboxes_with(|st| {
        let restarted = Flaky::new(st.policy.clone(), false, None);
        restarted.loses_tickets.store(true, SeqCst);
        st.policy = restarted;
    })
    .await;
    let mut c = connect(&s, MAIL).await;
    let r = write(&mut c, JO, &["x@example.org"], &message(JO, "")).await;
    assert_eq!(r.0, 451, "{}", r.1);
}

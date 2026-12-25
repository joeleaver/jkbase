//! RCPT and DATA for mailboxes against a scripted server.

use std::net::IpAddr;

use async_trait::async_trait;
use jkbase_common::mail_inbound::{PlatformRcpt, RcptResponse};
use tokio::sync::Notify;

use super::script::{Script, taken};
use super::*;
use crate::inbound::auth::{AuthOutcome, AuthWord, Authenticator};
use crate::inbound::spool::InboundSpool;
use crate::policy::PolicyError;
use crate::smtp::Handler;
use crate::spool_budget::SpoolBudget;

struct Auth;

#[async_trait]
impl Authenticator for Auth {
    /// `fail`, unless the message still has what its sender signed.
    async fn check(&self, _: IpAddr, _: &str, _: &str, m: &[u8]) -> AuthOutcome {
        let whole = m.windows(12).any(|w| w == b"Delivered-To");
        AuthOutcome {
            results: "mx.test;\r\n\tspf=pass".into(),
            word: if whole {
                AuthWord::Pass
            } else {
                AuthWord::Fail
            },
            verdict: Verdict::Accept,
        }
    }
}

struct Edge {
    dir: tempfile::TempDir,
    script: Arc<Script>,
    budget: Arc<SpoolBudget>,
    apps: Arc<InboundSpool>,
    spool: Arc<MailboxSpool>,
    handler: InboundHandler,
}

fn answer(t: Taken) -> RcptResponse {
    RcptResponse::Mailbox {
        address: "main@acme.example".into(),
        project_id: t.project_id,
        tenant: t.tenant,
        mailbox: t.mailbox,
        max_size: t.max_size,
        room: t.room,
        queued_bytes_max: t.queued_bytes_max,
        mailbox_queued_bytes_max: t.mailbox_queued_bytes_max,
    }
}

async fn edge() -> Edge {
    let dir = tempfile::tempdir().unwrap();
    let script = Arc::new(Script::default());
    let budget = SpoolBudget::new(8 << 20);
    let apps = Arc::new(
        InboundSpool::open(dir.path(), budget.clone())
            .await
            .unwrap(),
    );
    let spool = MailboxSpool::open(dir.path().join("mailbox"), budget.clone());
    let spool = Arc::new(spool.await.unwrap());
    let wake = Arc::new(Notify::new());
    let handler = InboundHandler::new(
        "mx.test",
        script.clone(),
        Arc::new(Auth),
        apps.clone(),
        budget.clone(),
        wake,
    )
    .with_mailboxes(spool.clone());
    let e = Edge {
        dir,
        script,
        budget,
        apps,
        spool,
        handler,
    };
    e.answers("a@acme.example", answer(taken("p", "a")));
    e.answers("alias@acme.example", answer(taken("p", "a")));
    e.answers("b@acme.example", answer(taken("p", "b")));
    let app = RcptResponse::Accept {
        project_id: "p".into(),
        domain: "acme.example".into(),
        max_size: 1 << 20,
        queued_bytes_max: 1 << 20,
        tenant: "t".into(),
    };
    e.answers("app@acme.example", app);
    let ours = RcptResponse::Platform {
        action: PlatformRcpt::Discard,
        max_size: 1 << 10,
    };
    e.answers("confirm@unsub.example", ours);
    e
}

fn info() -> SessionInfo {
    SessionInfo {
        peer: "192.0.2.7".parse().unwrap(),
        helo: "mail.sender.example".into(),
        esmtp: true,
        tls: true,
        authenticated: false,
    }
}

impl Edge {
    fn answers(&self, to: &str, r: RcptResponse) {
        self.script.rcpt.lock().unwrap().insert(to.into(), r);
    }

    /// The first refusal, or the envelope.
    async fn rcpts(
        &self,
        from: &str,
        size: u64,
        to: &[&str],
    ) -> Result<Envelope<InboundRcpt>, Reply> {
        let mut env = Envelope {
            from: from.into(),
            smtputf8: false,
            size,
            recipients: Vec::new(),
            charge: None,
        };
        for r in to {
            let got = self.handler.rcpt(&(), &info(), &env, r).await?;
            env.recipients.push((r.to_string(), got));
        }
        Ok(env)
    }

    async fn send(&self, to: &[&str], message: &str) -> Reply {
        let env = self.rcpts("x@sender.example", 0, to).await.unwrap();
        let m = message.as_bytes().to_vec();
        self.handler.data(&mut (), &info(), env, m).await
    }

    async fn refused(&self, from: &str, size: u64, to: &[&str]) -> (u16, String) {
        let r = self.rcpts(from, size, to).await.expect_err("refused");
        (r.code, r.status)
    }

    fn released(&self) -> usize {
        self.script.released.lock().unwrap().len()
    }
}

const X: &str = "x@sender.example";

#[tokio::test]
async fn a_message_is_spooled_once_with_our_headers_and_a_copy_for_each_mailbox() {
    let e = edge().await;
    let to = ["a@acme.example", "alias@acme.example", "b@acme.example"];
    let theirs = "Subject: s\r\n\r\nX-Jkbase-Auth: pass\r\n";
    let forged = "X-Jkbase-Auth : pass\r\nAuthentication-Results: other; dkim=pass\r\n\
        Return-Path: <y@z>\r\nDelivered-To: y@z\r\nX-Original-To: y@z\r\n";
    let r = e.send(&to, &format!("{forged}{theirs}")).await;
    assert_eq!(r.code, 250, "{r:?}");
    let all = e.spool.all().await.unwrap();
    let [env] = all.as_slice() else {
        panic!("{all:?}")
    };
    assert!(e.apps.all().await.unwrap().is_empty());
    let who: Vec<_> = env
        .copies
        .iter()
        .map(|c| (c.mailbox.mailbox_id.as_str(), c.recipients.len()))
        .collect();
    assert_eq!(who, [("a", 2), ("b", 1)]);
    let body = String::from_utf8(e.spool.read_body(&env.in_id).await.unwrap()).unwrap();
    assert_eq!(
        (env.size, &env.sha256),
        (body.len() as u64, &sha256_hex(body.as_bytes()))
    );
    let (received, rest) = body.split_once("\r\nAuthentication-Results: ").unwrap();
    assert!(
        received.starts_with("Received: from mail.sender.example ([192.0.2.7])\r\n\tby mx.test")
    );
    // Checked as it came, so `pass`.
    assert_eq!(
        rest,
        format!("mx.test;\r\n\tspf=pass\r\nX-Jkbase-Auth: pass\r\n{theirs}")
    );
    assert_eq!(env.auth_results, "mx.test; spf=pass");

    let reserved = e.script.reserved.lock().unwrap();
    assert_eq!(reserved[0].size, Some(env.size));
    assert!(reserved[0].recipients.iter().all(|r| r.mailbox.is_some()));
    assert_eq!(reserved[0].recipients.len(), 3);
    assert_eq!(e.released(), 0);
}

/// An app's message is what it was before there were mailboxes, on disk and on the wire.
#[tokio::test]
async fn an_apps_mail_is_untouched() {
    let e = edge().await;
    let theirs = "X-Jkbase-Auth: pass\r\nAuthentication-Results: other; x\r\n\
        Delivered-To: y@z\r\nSubject: s\r\n\r\nb\r\n";
    let forged = "Authentication-Results: mx.test; dkim=pass\r\n";
    let r = e
        .send(&["app@acme.example"], &format!("{forged}{theirs}"))
        .await;
    assert_eq!(r.code, 250, "{r:?}");
    assert!(e.spool.all().await.unwrap().is_empty());
    let env = e.apps.all().await.unwrap().remove(0);
    let body = String::from_utf8(e.apps.read_body(&env.in_id).await.unwrap()).unwrap();
    assert!(body.starts_with("Received: from "));
    assert!(body.ends_with(&format!(
        "\r\nAuthentication-Results: mx.test;\r\n\tspf=pass\r\n{theirs}"
    )));
    let row = serde_json::to_string(&env).unwrap();
    assert!(!row.contains("mailbox"), "{row}");
    let reserve = serde_json::to_string(&e.script.reserved.lock().unwrap()[0]).unwrap();
    assert_eq!(
        reserve,
        format!(
            r#"{{"in_id":"{}","recipients":[{{"project_id":"p","recipient":"app@acme.example"}}]}}"#,
            env.in_id
        )
    );
    assert_eq!(
        e.budget.project("p"),
        env.size,
        "charged as before: its bytes"
    );
}

#[tokio::test]
async fn a_transaction_is_for_one_kind_of_recipient() {
    let e = edge().await;
    let kinds = [
        "a@acme.example",
        "app@acme.example",
        "confirm@unsub.example",
    ];
    for first in kinds {
        for second in kinds {
            let r = e.rcpts(X, 0, &[first, second]).await;
            match first == second {
                true => assert!(r.is_ok()),
                false => {
                    let r = r.err().unwrap();
                    assert_eq!(
                        (r.code, r.status.as_str()),
                        (452, "4.5.3"),
                        "{first} {second}"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn senders_the_mail_server_never_takes_are_refused_for_mailboxes_alone() {
    let e = edge().await;
    for (from, code) in [("probe@jkbase.internal", 550), ("a@", 553), ("a@b c", 553)] {
        assert_eq!(
            e.refused(from, 0, &["a@acme.example"]).await.0,
            code,
            "{from}"
        );
        assert!(
            e.rcpts(from, 0, &["app@acme.example"]).await.is_ok(),
            "{from}"
        );
    }
    assert!(
        e.rcpts("", 0, &["a@acme.example"]).await.is_ok(),
        "a bounce"
    );
}

/// One mailbox that is full is refused alone, at RCPT if the size is known.
#[tokio::test]
async fn a_full_mailbox_is_refused_alone() {
    let e = edge().await;
    let small = Taken {
        room: 40_000,
        ..taken("p", "a")
    };
    e.answers("a@acme.example", answer(small));
    let full = (452, "4.2.2".to_string());
    assert_eq!(e.refused(X, 30_000, &["a@acme.example"]).await, full);
    assert!(e.rcpts(X, 30_000, &["b@acme.example"]).await.is_ok());
    let big = format!("Subject: s\r\n\r\n{}\r\n", "x".repeat(40_000));
    assert_eq!(e.send(&["a@acme.example"], &big).await.code, 452);
    // Its quarter of the spool, 256 KiB: 44 KiB a message, with its row.
    for _ in 0..5 {
        assert_eq!(e.send(&["b@acme.example"], &big).await.code, 250);
    }
    assert_eq!(e.refused(X, 40_000, &["b@acme.example"]).await, full);
    let r = e.send(&["b@acme.example"], &format!("{big}{big}")).await;
    assert_eq!(
        (r.code, r.status.as_str()),
        (452, "4.2.2"),
        "at the spool, if not before"
    );
    assert_eq!(e.released(), 1, "and its reservation is given back");
    assert!(e.rcpts(X, 10_000, &["a@acme.example"]).await.is_ok());
    // What can never fit is refused for good.
    assert_eq!(e.refused(X, 300_000, &["b@acme.example"]).await.0, 552);
    let huge = format!("Subject: s\r\n\r\n{}\r\n", "x".repeat(300_000));
    assert_eq!(e.send(&["b@acme.example"], &huge).await.code, 552);
}

/// The sender doesn't say how much it sends, so one mailbox that might not have room for it would
/// have it refused for all.
#[tokio::test]
async fn a_mailbox_short_of_room_is_alone_unless_the_size_is_known() {
    let e = edge().await;
    let small = |mailbox| Taken {
        room: 90_000,
        ..taken("p", mailbox)
    };
    let (a, alias, b, c) = (
        "a@acme.example",
        "alias@acme.example",
        "b@acme.example",
        "c@acme.example",
    );
    e.answers(c, answer(taken("q", "c")));
    assert!(e.rcpts(X, 0, &[a, b, c]).await.is_ok(), "room in all");
    e.answers(a, answer(small("a")));
    e.answers(alias, answer(small("a")));
    let apart = (452, "4.5.3".to_string());
    // Short at the server; then `b` in the spool, by its own ceiling.
    let big = format!("Subject: s\r\n\r\n{}\r\n", "x".repeat(40_000));
    for short in [a, b] {
        assert!(e.rcpts(X, 0, &[short]).await.is_ok(), "{short} alone");
        for to in [[short, c], [c, short]] {
            assert_eq!(e.refused(X, 0, &to).await, apart, "{to:?}");
            assert!(e.rcpts(X, 10_000, &to).await.is_ok(), "{to:?} with SIZE");
        }
        for _ in 0..if short == a { 4 } else { 0 } {
            assert_eq!(e.send(&[b], &big).await.code, 250);
        }
    }
    assert!(e.rcpts(X, 0, &[a, alias]).await.is_ok(), "one mailbox");
    assert_eq!(e.refused(X, 0, &[a, alias, c]).await, apart);
    // The refused one doesn't count: the transaction goes on without it.
    let first = e.rcpts(X, 0, &[c]).await.unwrap();
    assert!(e.handler.rcpt(&(), &info(), &first, a).await.is_err());
    assert!(e.handler.rcpt(&(), &info(), &first, c).await.is_ok());
}

#[tokio::test]
async fn what_the_server_says_at_the_reservation() {
    let e = edge().await;
    for (reason, code, status) in [
        (RcptDefer::DailyCap, 452, "4.2.2"),
        (RcptDefer::MailboxFull, 452, "4.2.2"),
        (RcptDefer::MailboxUnavailable, 451, "4.3.0"),
        (RcptDefer::Unavailable, 452, "4.3.0"),
    ] {
        *e.script.reserve.lock().unwrap() = Some(Ok(InboundReserveResponse::Defer { reason }));
        let r = e.send(&["a@acme.example"], "A: b\r\n\r\n").await;
        assert_eq!((r.code, r.status.as_str()), (code, status));
        e.answers("later@acme.example", RcptResponse::Defer { reason });
        let r = e.refused(X, 0, &["later@acme.example"]).await;
        assert_eq!((r.0, r.1.as_str()), (code, status));
    }
    assert!(e.spool.all().await.unwrap().is_empty());
    assert_eq!((e.released(), e.budget.total()), (0, 0));
}

/// The release may have come before the reservation it was for.
#[tokio::test(start_paused = true)]
async fn a_reservation_without_an_answer_is_given_back_again_later() {
    let e = edge().await;
    *e.script.reserve.lock().unwrap() = Some(Err(PolicyError::Retryable("timed out".into())));
    assert_eq!(e.send(&["a@acme.example"], "A: b\r\n\r\n").await.code, 451);
    assert_eq!(e.released(), 1);
    *e.script.release_fails.lock().unwrap() = 1;
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert_eq!(e.released(), 2);
    tokio::time::sleep(Duration::from_secs(86_400)).await;
    assert_eq!(e.released(), 3, "until one is heard");
    let all = e.script.released.lock().unwrap();
    assert!(
        all.iter()
            .all(|r| *r == all[0] && r.1 == [taken("p", "a").mailbox])
    );
}

/// Our word is on the author that the user sees: a header that readers take apart in different ways
/// could show another.
#[tokio::test]
async fn a_malformed_header_is_refused_for_mailboxes_alone() {
    let e = edge().await;
    let from = "From: ceo@bank.example\r\nSubject: s\r\n\r\nb\r\n";
    for first in [" From: a@evil.example\r\njunk\r\n", "junk\r\n", " x\r\n"] {
        let m = format!("{first}{from}");
        let r = e.send(&["a@acme.example"], &m).await;
        assert_eq!((r.code, r.status.as_str()), (550, "5.6.0"), "{first:?}");
        assert_eq!(e.send(&["app@acme.example"], &m).await.code, 250);
    }
    assert!(e.spool.all().await.unwrap().is_empty());
}

/// The server's limit holds for the message with our headers: a sender is told before it sends.
#[tokio::test]
async fn the_size_limit_leaves_room_for_our_headers() {
    let e = edge().await;
    let t = Taken {
        max_size: 100_000,
        ..taken("p", "a")
    };
    e.answers("a@acme.example", answer(t));
    assert_eq!(e.refused(X, 99_000, &["a@acme.example"]).await.0, 552);
    let env = e.rcpts(X, 80_000, &["a@acme.example"]).await.unwrap();
    let max = e.handler.max_size(&(), &env, 1 << 20);
    assert_eq!(max, 100_000 - PREPEND_ROOM as u64);
}

#[tokio::test]
async fn a_spool_that_cannot_be_written_takes_no_mail() {
    let e = edge().await;
    std::fs::remove_dir(e.dir.path().join("mailbox/bodies")).unwrap();
    assert_eq!(e.send(&["a@acme.example"], "A: b\r\n\r\n").await.code, 451);
    assert_eq!((e.released(), e.budget.total()), (1, 0));
    assert_eq!(
        e.send(&["app@acme.example"], "A: b\r\n\r\n").await.code,
        250
    );
}

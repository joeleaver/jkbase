//! Letters' `Message-ID`s, which the provider replaces, end to end against the real server side:
//! follow-ups name the ids that their recipients have, and replies are matched to the writer's.

use crate::common;

use common::events::{Flaky, Ids};
use common::gateway::*;
use common::letters::*;
use common::*;
use jkbase_common::mail_inbound::MailboxTarget;
use jkbase_common::mail_letter_ids::*;
use jkbase_mail::inbound::policy::{InboundPolicy, UdsInboundPolicy};
use jkbase_mail::policy::PolicyError;
use jkbase_mail::worker::Worker;
use std::sync::atomic::Ordering::SeqCst;

const HOST: &str = "ca-central-1.amazonses.com";
const ONE: &str = "one@acme.example";

/// A letter with these further headers goes to the provider: its id there, as it was spooled, and as
/// it was sent.
async fn sent(s: &Setup, vm: &str, from: &str, to: &str, extra: &str) -> (String, String, String) {
    let mut c = connect(s, vm).await;
    let id = queued(write(&mut c, from, &[to], &message(from, extra)).await);
    let spooled = s.edge.spool.read_body(&id).await.unwrap();
    assert_eq!(s.edge.letters.tick(now()).await.unwrap().settled, 1);
    let last = s.edge.capture.captured().pop().unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    (last.provider_id, text(spooled), text(last.raw))
}

async fn first(s: &Setup, to: &str) -> String {
    let (pid, spooled, raw) = sent(s, MAIL, JO, to, &format!("Message-ID: <{ONE}>\r\n")).await;
    assert_eq!(spooled, raw, "it names no other");
    pid
}

fn follow_up() -> String {
    format!("In-Reply-To: <{ONE}>\r\nReferences: <x@d.example>\r\n <{ONE}>\r\nX-Note: <{ONE}>\r\n")
}

/// `spooled` with the two fields naming `pid`, and not a byte else changed.
fn naming(spooled: &str, pid: &str) -> String {
    let new = format!("<{pid}@{HOST}>");
    let one = format!("<{ONE}>");
    let (head, note) = spooled.split_once("X-Note").unwrap();
    assert_eq!(head.matches(&one).count(), 2, "{spooled}");
    format!("{}X-Note{note}", head.replace(&one, &new))
}

/// What the server says that the writers of `project` call these.
async fn known(s: &Setup, project: &str, pids: &[&String]) -> Vec<String> {
    let plane = s.h.store.mailbox_plane(project).unwrap().unwrap();
    let of = LetterIdsFor::Mailbox(MailboxTarget {
        mbx_id: plane.mbx_id,
        mailbox_id: "any".into(),
    });
    let ids = pids.iter().map(|p| p.to_string()).collect();
    let client = UdsInboundPolicy::new(&s.h.sock);
    let ids = client.letter_ids(&LetterIdsRequest { of, ids }).await;
    ids.unwrap().into_values().collect()
}

/// The mail program submits a letter once for each domain, all with one id; each has its own from
/// the provider.
#[tokio::test]
async fn a_follow_up_names_the_letter_as_its_recipients_have_it() {
    let s = mailboxes().await;
    let org = first(&s, "ann@example.org").await;
    let net = first(&s, "bob@example.net").await;
    assert_ne!(org, net);
    for (to, pid) in [("ann@example.org", &org), ("else@EXAMPLE.net", &net)] {
        let (_, spooled, raw) = sent(&s, MAIL, JO, to, &follow_up()).await;
        assert_eq!(raw, naming(&spooled, pid), "{to}");
    }
    assert_eq!(known(&s, PROJECT, &[&org, &net]).await, [ONE, ONE]);
}

#[tokio::test]
async fn another_projects_pairs_are_neither_used_nor_told() {
    let s = mailboxes().await;
    let pid = first(&s, "ann@example.org").await;
    let (_, spooled, raw) = sent(&s, OTHER_MAIL, EVE, "ann@example.org", &follow_up()).await;
    assert_eq!(raw, spooled);
    assert!(known(&s, "p3", &[&pid]).await.is_empty());
    // Nor can one be changed by a letter with the same id.
    let extra = format!("Message-ID: <{ONE}>\r\n");
    let (eves, ..) = sent(&s, OTHER_MAIL, EVE, "ann@example.org", &extra).await;
    let (_, spooled, raw) = sent(&s, MAIL, JO, "ann@example.org", &follow_up()).await;
    assert_eq!(raw, naming(&spooled, &pid));
    assert_eq!(known(&s, "p3", &[&pid, &eves]).await, [ONE]);
}

/// A refusal, or no answer at all: it goes at this try, as it was written.
#[tokio::test]
async fn without_an_answer_a_letter_goes_as_it_is() {
    let s = mailboxes().await;
    first(&s, "ann@example.org").await;
    for ids in [Ids::Refused, Ids::Hang] {
        let mut c = connect(&s, MAIL).await;
        let msg = message(JO, &follow_up());
        let id = queued(write(&mut c, JO, &["ann@example.org"], &msg).await);
        let spooled = s.edge.spool.read_body(&id).await.unwrap();
        let p = Flaky::new(s.h.policy.clone(), false, None);
        *p.ids.lock().unwrap() = ids;
        let w = Worker::letters(s.edge.spool.clone(), p, s.edge.capture.clone());
        assert_eq!(w.tick(now()).await.unwrap().settled, 1);
        assert_eq!(s.edge.capture.captured().pop().unwrap().raw, spooled);
    }
}

/// The edge stops after the provider took the letter and before the server heard of it. The spool
/// has both ids, so the pair is made by the next report.
#[tokio::test]
async fn a_crash_before_the_report_keeps_the_pair() {
    let s = mailboxes().await;
    let mut c = connect(&s, MAIL).await;
    let msg = message(JO, &format!("Message-ID: <{ONE}>\r\n"));
    queued(write(&mut c, JO, &["ann@example.org"], &msg).await);
    let deaf = Flaky::new(s.h.policy.clone(), false, None);
    deaf.hangs.store(true, SeqCst);
    let w = Worker::letters(s.edge.spool.clone(), deaf.clone(), s.edge.capture.clone());
    let tick = tokio::spawn(async move { w.tick(now()).await.unwrap() });
    deaf.reporting.notified().await;
    tick.abort();
    assert!(tick.await.unwrap_err().is_cancelled());
    let pid = s.edge.capture.captured().pop().unwrap().provider_id;
    assert!(known(&s, PROJECT, &[&pid]).await.is_empty());
    assert_eq!(s.edge.letters.tick(now() + 60).await.unwrap().settled, 1);
    assert_eq!(s.edge.capture.captured().len(), 1);
    assert_eq!(known(&s, PROJECT, &[&pid]).await, [ONE]);
}

/// The project's app may name the same ids. Its mail goes byte for byte as it was spooled, and makes
/// no pairs.
#[tokio::test]
async fn an_apps_mail_isnt_touched() {
    let s = mailboxes().await;
    first(&s, "bob@example.org").await;
    let from = "app@acme.example";
    let mut c = connect(&s, APP).await;
    let msg = message(from, &(follow_up() + "Message-ID: <two@acme.example>\r\n"));
    let id = queued(write(&mut c, from, &["bob@example.org"], &msg).await);
    let spooled = s.edge.spool.read_body(&id).await.unwrap();
    assert!(String::from_utf8_lossy(&spooled).contains(&follow_up()));
    assert_eq!(s.edge.worker.tick(now()).await.unwrap().settled, 1);
    let got = s.edge.capture.captured().pop().unwrap();
    assert_eq!(got.raw, spooled);
    assert!(known(&s, PROJECT, &[&got.provider_id]).await.is_empty());
}

#[tokio::test]
async fn more_than_fifty_ids_are_refused() {
    let s = mailboxes().await;
    let client = UdsInboundPolicy::new(&s.h.sock);
    for (n, ok) in [(MAX_LETTER_IDS, true), (MAX_LETTER_IDS + 1, false)] {
        let send_id = "snd_none".to_string();
        let r = LetterIdsRequest {
            of: LetterIdsFor::Letter { send_id },
            ids: vec![ONE.into(); n],
        };
        match client.letter_ids(&r).await {
            Ok(ids) => assert!(ok && ids.is_empty()),
            Err(e) => assert!(!ok && matches!(e, PolicyError::Final(400)), "{e}"),
        }
    }
}

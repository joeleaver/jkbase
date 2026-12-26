use std::path::Path;
use std::sync::Arc;

use jkbase_common::mail_inbound::{DeliverResponse, sha256_hex};

use super::super::script::{Ids, Meets, Script, open, spool, taken};
use super::super::spool::MailboxSpool;
use super::*;
use crate::now_unix;
use crate::policy::PolicyError;

const HOST: &str = "ca-central-1.amazonses.com";

/// A reply to the letter that the provider calls `p-1`, and its writer `own@acme.example`.
fn reply(id: &str) -> String {
    format!(
        "X-Jkbase-Auth: pass\r\nDKIM-Signature: v=1; h=in-reply-to\r\nIn-Reply-To: <{id}>\r\n\
         References: <else@d.example>\r\n\t<{id}>\r\nSubject: <{id}>\r\n\r\n\
         In-Reply-To: <{id}>\r\n\r\nbody\r\n"
    )
}

fn as_sent() -> String {
    reply(&format!("p-1@{HOST}"))
}

/// The same with its two fields as the writer's program knows them.
fn as_known() -> String {
    let (head, body) = as_sent()
        .split_once("\r\n\r\n")
        .map(|(h, b)| (h.to_string(), b.to_string()))
        .unwrap();
    let (fields, subject) = head.split_once("Subject").unwrap();
    let fields = fields.replace(&format!("p-1@{HOST}"), "own@acme.example");
    format!("{fields}Subject{subject}\r\n\r\n{body}")
}

fn knows(project: &str, provider: &str, own: &str) -> Ids {
    let mbx_id = format!("mbx-{project}");
    Ids::Known(vec![(mbx_id, provider.into(), own.into())])
}

struct Case {
    _dir: tempfile::TempDir,
    s: Arc<MailboxSpool>,
    p: Arc<Script>,
}

impl Case {
    async fn new(ids: Ids, message: &[u8], to: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path()).await;
        let to: Vec<_> = to.iter().map(|p| taken(p, p)).collect();
        spool(&s, "in_01", &to, message.to_vec(), now_unix())
            .await
            .unwrap();
        let p = Arc::new(Script::default());
        *p.ids.lock().unwrap() = ids;
        Self { _dir: dir, s, p }
    }

    fn file(&self) -> std::path::PathBuf {
        let dir: &Path = self._dir.path();
        dir.join("bodies/in_01")
    }

    async fn settle(&self) {
        MailboxDispatcher::new(self.s.clone(), self.p.clone())
            .settle()
            .await;
    }

    /// What `mailbox` was offered last; its hash is always that of its bytes.
    fn got(&self, mailbox: &str) -> Vec<u8> {
        let offered = self.p.offered.lock().unwrap();
        let of = |m: &jkbase_common::mail_inbound::DeliverMeta| {
            m.mailbox.as_ref().is_some_and(|t| t.mailbox_id == mailbox)
        };
        let (m, body, _) = offered.iter().rfind(|(m, ..)| of(m)).expect("offered");
        assert_eq!(m.body_sha256, sha256_hex(body));
        body.clone()
    }
}

/// Each copy gets its own project's ids, from one spooled message.
#[tokio::test]
async fn a_reply_names_the_letter_as_its_writer_knows_it() {
    let sent = as_sent();
    let ids = knows("a", "p-1", "own@acme.example");
    let c = Case::new(ids, sent.as_bytes(), &["a", "b"]).await;
    c.settle().await;
    assert_eq!(String::from_utf8(c.got("a")).unwrap(), as_known());
    assert_eq!(c.got("b"), sent.as_bytes(), "not b's pair");
    assert!(c.s.all().await.unwrap().is_empty());
    let asked = c.p.asked.lock().unwrap();
    assert_eq!(asked.len(), 2);
    assert!(asked.iter().all(|r| r.ids == ["p-1"]), "{asked:?}");
}

/// Larger than what is read at once, so its head ends within the first piece and the rest follows.
#[tokio::test]
async fn a_large_message_arrives_whole() {
    let more = "0123456789abcdef".repeat(10_000);
    let sent = as_sent() + &more;
    let ids = knows("a", "p-1", "own@acme.example");
    let c = Case::new(ids, sent.as_bytes(), &["a"]).await;
    c.settle().await;
    assert!(c.got("a") == (as_known() + &more).as_bytes());
}

/// No answer, a refusal, silence: the copy goes at once, as it came.
#[tokio::test(start_paused = true)]
async fn without_an_answer_it_goes_as_it_is() {
    for ids in [
        Ids::Fails(PolicyError::Final(400)),
        Ids::Fails(PolicyError::Retryable("HTTP 404".into())),
        Ids::Hangs,
        Ids::Known(vec![]),
        knows("a", "p-1", "own@acme.example>\r\nBcc: <x@y"),
    ] {
        let c = Case::new(ids, as_sent().as_bytes(), &["a"]).await;
        let began = tokio::time::Instant::now();
        c.settle().await;
        assert_eq!(c.got("a"), as_sent().as_bytes());
        assert!(c.s.all().await.unwrap().is_empty());
        assert_eq!(c.p.asked.lock().unwrap().len(), 1);
        assert!(began.elapsed() <= crate::letter_ids::ANSWER_WITHIN * 2);
    }
}

/// Mail that names no letter of the provider's isn't asked about.
#[tokio::test]
async fn other_mail_isnt_asked_about() {
    for m in [
        "Subject: s\r\n\r\nIn-Reply-To: <p-1@ca-central-1.amazonses.com>\r\n\r\n",
        "In-Reply-To: <p-1@d.example>\r\n\r\nb",
        "In-Reply-To: <p-1@ca-central-1.amazonses.com>\r\nno end",
        "",
    ] {
        let ids = knows("a", "p-1", "own@acme.example");
        let c = Case::new(ids, m.as_bytes(), &["a"]).await;
        c.settle().await;
        assert_eq!(c.got("a"), m.as_bytes());
        assert!(c.p.asked.lock().unwrap().is_empty(), "{m:?}");
    }
}

/// A file that changed on disk isn't given a hash that makes it right: it is told by the old one, as
/// it would be without this.
#[tokio::test]
async fn a_damaged_file_is_still_found_out() {
    let ids = knows("a", "p-1", "own@acme.example");
    let c = Case::new(ids, as_sent().as_bytes(), &["a"]).await;
    let damaged = as_sent().replace("body", "bodx");
    std::fs::write(c.file(), &damaged).unwrap();
    // As the server does with bytes that aren't those it was told of.
    c.p.meets("a", Meets::Status(400));
    c.settle().await;
    {
        let offered = c.p.offered.lock().unwrap();
        assert_eq!(offered[0].0.body_sha256, sha256_hex(as_sent().as_bytes()));
        assert_eq!(offered[0].1, damaged.as_bytes());
    }
    let e = c.s.get("in_01").await.unwrap().unwrap();
    assert!(e.body_damage.is_some());
}

/// The server takes no message over its limit, so none is made longer than that.
#[tokio::test]
async fn it_doesnt_grow_past_the_limit() {
    let own = format!("{}@acme.example", "o".repeat(100));
    let grows = {
        let new = as_known().replace("own@acme.example", &own);
        new.len() - as_sent().len()
    };
    for (over, want) in [(0, true), (1, false)] {
        let mut sent = as_sent().into_bytes();
        sent.resize(MAX_INBOUND_MESSAGE_BYTES as usize - grows + over, b'x');
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path()).await;
        let mut to = taken("a", "a");
        (to.queued_bytes_max, to.mailbox_queued_bytes_max) = (1 << 30, 1 << 30);
        spool(&s, "in_01", &[to], sent.clone(), now_unix())
            .await
            .unwrap();
        let p = Arc::new(Script::default());
        *p.ids.lock().unwrap() = knows("a", "p-1", &own);
        p.meets("a", Meets::Says(DeliverResponse::Delivered));
        let c = Case { _dir: dir, s, p };
        c.settle().await;
        let got = c.got("a");
        assert_eq!(got != sent, want);
        assert!(got.len() as u64 <= MAX_INBOUND_MESSAGE_BYTES);
    }
}

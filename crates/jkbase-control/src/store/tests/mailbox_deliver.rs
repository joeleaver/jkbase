//! A mailbox's copy on its way from the edge to the VM and back, on the socket's own route, with a
//! mail server that does what a test tells it to.

use super::mail_inbound::{all, inbound, report};
use super::mailbox_held::{accept, one, target, to};
use super::mailboxes::{FREE, NOW, mbx};
use super::*;
use crate::mail::inbound::{AppOutcome, InboundEdge, InboundHost, inbound_router};
use crate::mail::mailbox_deliver::{MailboxHost, Message, OVER_AFTER, Times, Tried};
use crate::store::test_support::by;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode};
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_inbound::*;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt;

#[path = "mailbox_pieces.rs"]
mod pieces;
#[path = "mailbox_probe.rs"]
mod probe;

/// Of one VM.
const PER_VM: usize = 3;
const JO: &str = "jo@a.example";
const LETTER: &[u8] = b"Message-ID: <1@else>\r\n\r\nhi\r\n";

type Say = dyn Fn(&ReadyCopy) -> Tried + Send + Sync;

/// The mail servers of all projects.
struct Vms {
    say: Box<Say>,
    /// Mailboxes (by address) whose letters are taken in and then nothing more is heard.
    hang: Mutex<BTreeSet<String>>,
    go_on: Notify,
    /// Every letter there was, by the address of its mailbox.
    got: Mutex<Vec<(String, Bytes)>>,
    now: AtomicUsize,
    most: AtomicUsize,
}

impl Vms {
    fn new(say: impl Fn(&ReadyCopy) -> Tried + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            say: Box::new(say),
            hang: Mutex::default(),
            go_on: Notify::new(),
            got: Mutex::default(),
            now: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
        })
    }

    fn hangs(&self, address: &str) {
        self.hang.lock().unwrap().insert(address.into());
    }

    fn got(&self) -> usize {
        self.got.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl MailboxHost for Vms {
    async fn deliver(&self, copy: &ReadyCopy, message: &mut Message, times: Times) -> Tried {
        assert!(times.send_by < times.over_by);
        let address = copy.mailbox.address.clone();
        let now = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        let mut all = Vec::new();
        loop {
            match message.next().await {
                Ok(Some(piece)) => all.extend_from_slice(&piece),
                Ok(None) => break,
                Err(_) => {
                    self.now.fetch_sub(1, Ordering::SeqCst);
                    return Tried::Held(HeldWhy::Refused, "of no matter".into());
                }
            }
        }
        self.got.lock().unwrap().push((address.clone(), all.into()));
        let hangs = self.hang.lock().unwrap().contains(&address);
        if hangs {
            tokio::select! {
                () = self.go_on.notified() => {}
                () = tokio::time::sleep_until(times.over_by) => {
                    self.now.fetch_sub(1, Ordering::SeqCst);
                    return Tried::Held(HeldWhy::Failed, "too slow".into());
                }
            }
        }
        self.now.fetch_sub(1, Ordering::SeqCst);
        (self.say)(copy)
    }

    async fn notify(&self, _: &MailboxPlane, _: &Mailbox, _: &[u8], _: Times) -> Tried {
        panic!("no letter failed")
    }
}

/// An app that takes everything, at once.
struct App;

#[async_trait::async_trait]
impl InboundHost for App {
    fn live_inbound(&self, _: &str) -> Option<MailInboundConfig> {
        Some(inbound(&["*"]))
    }
    async fn post_to_app(
        &self,
        _: &str,
        _: &str,
        _: Vec<(&'static str, String)>,
        body: Bytes,
    ) -> AppOutcome {
        assert_eq!(body, LETTER);
        AppOutcome::Status(200)
    }
    fn mx_tls(&self) -> Option<(String, String)> {
        None
    }
}

#[derive(Clone)]
struct Edge(axum::Router);

fn meta(in_id: &str, mailbox: Option<MailboxTarget>) -> DeliverMeta {
    DeliverMeta {
        in_id: in_id.into(),
        project_id: "a".into(),
        recipient: "info@a.example".into(),
        envelope_from: String::new(),
        auth_results: "mx; spf=none".into(),
        remote_ip: "192.0.2.1".into(),
        body_sha256: jkbase_common::mail_inbound::sha256_hex(LETTER),
        mailbox,
        body_lost: false,
    }
}

impl Edge {
    fn new(s: &Store, vms: &Arc<Vms>) -> Self {
        let mut e = InboundEdge::new(s.clone(), Arc::new(App), "m.jkbase.test");
        e.mailboxes = true;
        e.mailbox_host = Some(vms.clone());
        e.now = || NOW;
        Self(inbound_router(Arc::new(e)))
    }

    async fn send(&self, body: Body) -> (StatusCode, Bytes) {
        let req = Request::post(PATH_INBOUND_DELIVER).body(body).unwrap();
        let r = self.0.clone().oneshot(req).await.unwrap();
        (r.status(), to_bytes(r.into_body(), 1 << 16).await.unwrap())
    }

    async fn give(&self, meta: &DeliverMeta) -> DeliverResponse {
        let line = serde_json::to_vec(meta).unwrap();
        let (code, said) = self.send([&line, &b"\n"[..], LETTER].concat().into()).await;
        assert_eq!(code, StatusCode::OK);
        serde_json::from_slice(&said).unwrap()
    }

    async fn deliver(&self, in_id: &str, t: &MailboxTarget) -> DeliverResponse {
        self.give(&meta(in_id, Some(t.clone()))).await
    }

    /// On its way, and with the VM.
    async fn begins(&self, vms: &Vms, in_id: &str, t: &MailboxTarget) -> Going {
        let (edge, in_id, t, before) = (self.clone(), in_id.to_string(), t.clone(), vms.got());
        let going = tokio::spawn(async move { edge.deliver(&in_id, &t).await });
        while vms.got() == before {
            assert!(!going.is_finished());
            sleep(Duration::from_millis(1)).await;
        }
        going
    }
}

type Going = tokio::task::JoinHandle<DeliverResponse>;

/// Another mailbox, with a letter that waits.
fn with_letter(s: &Store, project: &str, name: &str, in_id: &str) -> MailboxTarget {
    let (tenant, address) = (
        if project == "a" { "t1" } else { "t2" },
        format!("{name}@{project}.example"),
    );
    let m = s.add_mailbox(project, by(tenant), &address, None, FREE, NOW);
    let m = m.unwrap().unwrap();
    let mbx_id = mbx(s, project);
    s.mailbox_applied(&mbx_id, &m.id, m.revision, "7").unwrap();
    let t = MailboxTarget {
        mbx_id,
        mailbox_id: m.id,
    };
    let to = AcceptedRecipient {
        project_id: project.into(),
        recipient: address,
        mailbox: Some(t.clone()),
    };
    accept(s, in_id, &[to]);
    t
}

fn state(s: &Store, t: &MailboxTarget, in_id: &str) -> MailboxCopyState {
    s.mailbox_copy(t, in_id).unwrap().unwrap().state
}

fn is_later(r: &DeliverResponse, why: &str) {
    let said = matches!(r, DeliverResponse::Retry { reason, .. } if reason.contains(why));
    assert!(said, "{r:?}, not {why}");
}

/// It has nothing to do with the letter.
fn is_soon(r: &DeliverResponse, why: &str) {
    is_later(r, why);
    assert!(
        matches!(r, DeliverResponse::Retry { soon: true, .. }),
        "{r:?}"
    );
}

fn takes(s: &Store) -> bool {
    matches!(s.mailbox_rcpt(JO).unwrap(), MailboxRcpt::Take { .. })
}

#[tokio::test]
async fn a_stored_letter_is_settled_and_not_offered_again() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let vms = Vms::new(|_| Tried::Stored);
    let edge = Edge::new(&s, &vms);
    for _ in 0..2 {
        assert_eq!(edge.deliver("in_01", &t).await, DeliverResponse::Delivered);
        assert_eq!(
            state(&s, &t, "in_01"),
            MailboxCopyState::Delivered { at: NOW }
        );
        assert_eq!(*vms.got.lock().unwrap(), [(JO.into(), LETTER.into())]);
    }
}

/// Every other end keeps it, and says why; the mailbox itself is shut by one of them alone.
#[tokio::test]
async fn what_isnt_stored_waits() {
    for why in [HeldWhy::Refused, HeldWhy::NoRoom, HeldWhy::Failed] {
        let (_d, s, jo) = one();
        let t = target(&s, &jo);
        accept(&s, "in_01", &to(&s, &jo, &[JO]));
        accept(&s, "in_02", &to(&s, &jo, &[JO]));
        let vms = Vms::new(move |_| Tried::Held(why, "because".into()));
        for _ in 0..2 {
            is_later(&Edge::new(&s, &vms).deliver("in_01", &t).await, "because");
            let held = Some(Held { why, since: NOW });
            assert_eq!(state(&s, &t, "in_01"), MailboxCopyState::Waiting { held });
            assert_eq!(takes(&s), why != HeldWhy::Refused, "{why:?}");
        }
        assert!(!s.list_mailboxes("a").unwrap().unwrap()[0].pending());
        // One that arrives opens it.
        let vms = Vms::new(|_| Tried::Stored);
        let r = Edge::new(&s, &vms).deliver("in_02", &t).await;
        assert_eq!(r, DeliverResponse::Delivered);
        assert!(takes(&s));
    }
}

/// The reconciler's word opens a refused mailbox only where no refused letter is left that would tell.
#[tokio::test]
async fn the_reconciler_opens_it_with_none_left_to_try() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    s.hold_mailbox_copy(&t, "in_01", HeldWhy::Refused, false, NOW)
        .unwrap();
    let confirm = || {
        s.mailbox_applied(&t.mbx_id, &jo.id, jo.revision, "7")
            .unwrap()
    };
    assert!(confirm() && !takes(&s));
    s.set_mailbox_copy_aside(&t, "in_01", NOW).unwrap();
    assert!(!takes(&s));
    assert!(confirm() && takes(&s));
}

/// The server ends between the VM's `250` and the record of it: the same letter twice, never none.
#[tokio::test]
async fn a_crash_before_the_record_brings_it_twice() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let vms = Vms::new(|_| Tried::Stored);
    vms.hangs(JO);
    let going = Edge::new(&s, &vms).begins(&vms, "in_01", &t).await;
    assert_eq!(
        state(&s, &t, "in_01"),
        MailboxCopyState::Waiting { held: None }
    );
    // Another server, that knows only the store.
    vms.hang.lock().unwrap().clear();
    let r = Edge::new(&s, &vms).deliver("in_01", &t).await;
    assert_eq!(r, DeliverResponse::Delivered);
    let got = vms.got.lock().unwrap().clone();
    assert!(got.len() == 2 && got[0] == got[1]);
    going.abort();
}

/// The edge gives up on its call: what became of the letter is written down all the same, and its
/// next try waits for that.
#[tokio::test]
async fn an_edge_that_hangs_up_gets_the_answer_next_time() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let vms = Vms::new(|_| Tried::Stored);
    vms.hangs(JO);
    let edge = Edge::new(&s, &vms);
    let going = edge.begins(&vms, "in_01", &t).await;
    going.abort();
    assert!(going.await.unwrap_err().is_cancelled());
    let again = {
        let (edge, t) = (edge.clone(), t.clone());
        tokio::spawn(async move { edge.deliver("in_01", &t).await })
    };
    sleep(Duration::from_millis(50)).await;
    assert!(!again.is_finished() && vms.got() == 1);
    vms.go_on.notify_one();
    assert_eq!(again.await.unwrap(), DeliverResponse::Delivered);
    assert_eq!(vms.got(), 1);
}

/// A VM that never answers has its own places, and the app and everybody else theirs.
#[tokio::test(start_paused = true)]
async fn who_hangs_holds_up_nobody_else() {
    let (_d, s, jo) = one();
    let vms = Vms::new(|_| Tried::Stored);
    let edge = Edge::new(&s, &vms);
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    accept(&s, "in_02", &to(&s, &jo, &[JO]));
    vms.hangs(JO);
    let begun = Instant::now();
    let mut going = vec![edge.begins(&vms, "in_01", &t).await];
    // The same mailbox: one at a time. That isn't a try, and nothing is wrong with the letter.
    is_later(&edge.deliver("in_02", &t).await, "busy");
    assert_eq!(
        state(&s, &t, "in_02"),
        MailboxCopyState::Waiting { held: None }
    );
    // Its colleague's goes on.
    let al = with_letter(&s, "a", "al", "in_03");
    assert_eq!(edge.deliver("in_03", &al).await, DeliverResponse::Delivered);

    // As many mailboxes of the VM as it has places.
    for n in 1..PER_VM {
        let name = format!("m{n}");
        vms.hangs(&format!("{name}@a.example"));
        let id = format!("in_1{n}");
        let t = with_letter(&s, "a", &name, &id);
        going.push(edge.begins(&vms, &id, &t).await);
    }
    let last = with_letter(&s, "a", "last", "in_04");
    is_later(&edge.deliver("in_04", &last).await, "busy");
    // Another project's, and the app of the very project, at once.
    let before = Instant::now();
    let bo = with_letter(&s, "b", "bo", "in_05");
    assert_eq!(edge.deliver("in_05", &bo).await, DeliverResponse::Delivered);
    let app = report("in_06", "a", &["info@a.example"]);
    let taken = s.record_mail_inbound_accepted(&app, NOW, &all).unwrap();
    assert!(taken);
    s.mail_inbound_secret("a").unwrap();
    let r = edge.give(&meta("in_06", None)).await;
    assert_eq!(r, DeliverResponse::Delivered);
    assert!(before.elapsed() < Duration::from_secs(1));

    for going in going {
        is_later(&going.await.unwrap(), "too slow");
    }
    // The edge waits 90 s.
    assert!(begun.elapsed() < OVER_AFTER + Duration::from_secs(15));
    assert_eq!(vms.most.load(Ordering::SeqCst), PER_VM + 1);
    // And the places are free again, once it has rested.
    vms.hang.lock().unwrap().clear();
    is_later(&edge.deliver("in_02", &t).await, "busy");
    sleep(OVER_AFTER).await;
    assert_eq!(edge.deliver("in_02", &t).await, DeliverResponse::Delivered);
    assert_eq!(
        edge.deliver("in_04", &last).await,
        DeliverResponse::Delivered
    );
}

/// What the store says while the VM was at it goes before what the VM did.
#[tokio::test]
async fn purged_or_deleted_meanwhile() {
    for stored in [true, false] {
        let (_d, s, jo) = one();
        let t = target(&s, &jo);
        accept(&s, "in_01", &to(&s, &jo, &[JO]));
        let store = s.clone();
        let vms = Vms::new(move |_| {
            store.delete_mailbox_plane("a", NOW).unwrap();
            match stored {
                true => Tried::Stored,
                false => Tried::Held(HeldWhy::Failed, "gone".into()),
            }
        });
        let r = Edge::new(&s, &vms).deliver("in_01", &t).await;
        assert_eq!(r, DeliverResponse::Purged);
    }
    // A deleted mailbox takes nothing, and its mail waits for `undelete` or the purge.
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    s.delete_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    let vms = Vms::new(|_| Tried::Stored);
    let edge = Edge::new(&s, &vms);
    is_later(&edge.deliver("in_01", &t).await, "deleted");
    assert_eq!(vms.got(), 0);
    s.restore_mailbox("a", by("t1"), JO, NOW).unwrap().unwrap();
    assert_eq!(edge.deliver("in_01", &t).await, DeliverResponse::Delivered);
}

/// A body whose second half comes after a while, and whether it was read to its end.
struct Slow {
    first: Option<Bytes>,
    rest: std::pin::Pin<Box<tokio::time::Sleep>>,
    read: Arc<std::sync::atomic::AtomicBool>,
}

fn slow(first: &[u8], after: Duration) -> (Body, Arc<std::sync::atomic::AtomicBool>) {
    let read: Arc<std::sync::atomic::AtomicBool> = Arc::default();
    let body = Slow {
        first: Some(Bytes::copy_from_slice(first)),
        rest: Box::pin(sleep(after)),
        read: read.clone(),
    };
    (Body::new(body), read)
}

impl axum::body::HttpBody for Slow {
    type Data = Bytes;
    type Error = axum::Error;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<std::result::Result<hyper::body::Frame<Bytes>, axum::Error>>> {
        use std::future::Future;
        if let Some(data) = self.first.take() {
            return std::task::Poll::Ready(Some(Ok(hyper::body::Frame::data(data))));
        }
        self.rest.as_mut().poll(cx).map(|()| {
            self.read.store(true, Ordering::SeqCst);
            None
        })
    }
}

/// An answer that needs no message still waits for it: one sent before is lost when the connection
/// closes on an edge that is still writing, and the edge would ask for ever.
#[tokio::test(start_paused = true)]
async fn an_early_answer_waits_until_the_edge_has_said_all() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let end = MailboxCopyEnd::Delivered;
    s.settle_mailbox_copy(&t, "in_01", end, NOW).unwrap();
    let edge = Edge::new(&s, &Vms::new(|_| panic!("offered again")));
    let line = serde_json::to_vec(&meta("in_01", Some(t))).unwrap();
    let (body, read) = slow(&[&line, &b"\nMess"[..]].concat(), Duration::from_secs(1));
    let (_, said) = edge.send(body).await;
    let said: DeliverResponse = serde_json::from_slice(&said).unwrap();
    assert_eq!(said, DeliverResponse::Delivered);
    assert!(read.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn a_body_that_isnt_right_is_nobodys_letter_and_no_try() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let vms = Vms::new(|_| Tried::Stored);
    let edge = Edge::new(&s, &vms);
    let line = serde_json::to_vec(&meta("in_01", Some(t.clone()))).unwrap();
    let too_long = vec![b'x'; MAX_INBOUND_MESSAGE_BYTES as usize + 1];
    for body in [
        [&line, &b"\nother"[..]].concat(),
        [&line, &b"\n"[..], &too_long].concat(),
        line.clone(),
        [b"{}\n", LETTER].concat(),
        vec![b' '; 1 << 20],
        Vec::new(),
    ] {
        let (code, _) = edge.send(body.into()).await;
        assert_eq!(code, StatusCode::BAD_REQUEST);
    }
    // One that never ends keeps the mailbox's place only so long.
    for begun in [&line[..9], &[&line, &b"\nMess"[..]].concat()] {
        let (body, _) = slow(begun, Duration::MAX);
        let (code, said) = timeout(OVER_AFTER, edge.send(body)).await.unwrap();
        assert_eq!(code, StatusCode::OK);
        is_later(&serde_json::from_slice(&said).unwrap(), "timed out");
    }
    assert_eq!(vms.got(), 0);
    assert_eq!(
        state(&s, &t, "in_01"),
        MailboxCopyState::Waiting { held: None }
    );
    assert_eq!(edge.deliver("in_01", &t).await, DeliverResponse::Delivered);
}

/// The largest there may be, whole.
#[tokio::test]
async fn the_largest_letter() {
    let (_d, s, jo) = one();
    let t = target(&s, &jo);
    accept(&s, "in_01", &to(&s, &jo, &[JO]));
    let vms = Vms::new(|_| Tried::Stored);
    let letter = b"0123456789abcde\n".repeat(MAX_INBOUND_MESSAGE_BYTES as usize / 16);
    let mut meta = meta("in_01", Some(t));
    meta.body_sha256 = jkbase_common::mail_inbound::sha256_hex(&letter);
    let line = serde_json::to_vec(&meta).unwrap();
    let body = [&line, &b"\n"[..], &letter].concat();
    let (_, said) = Edge::new(&s, &vms).send(body.into()).await;
    let said: DeliverResponse = serde_json::from_slice(&said).unwrap();
    assert_eq!(said, DeliverResponse::Delivered);
    assert!(vms.got.lock().unwrap()[0].1 == letter);
}

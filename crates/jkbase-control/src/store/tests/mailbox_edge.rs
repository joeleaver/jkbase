//! The edge's calls about mailboxes, on the socket's own routes, with mailboxes on and off.

use super::mail_inbound::{all, inbound, report};
use super::mailbox_held::{one, reported, target, to};
use super::mailboxes::NOW;
use super::*;
use crate::mail::inbound::{AppOutcome, InboundEdge, InboundHost, inbound_router};
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode};
use jkbase_common::config::MailInboundConfig;
use jkbase_common::mail_inbound::*;
use serde::{Serialize, de::DeserializeOwned};
use tower::ServiceExt;

const JO: &str = "jo@a.example";

/// An app that takes every address, and must be handed nothing.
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
        _: Bytes,
    ) -> AppOutcome {
        panic!("a mailbox's message was handed to the app")
    }
    fn mx_tls(&self) -> Option<(String, String)> {
        None
    }
}

struct Edge(axum::Router);

impl Edge {
    fn new(s: &Store, mailboxes: bool) -> Self {
        let mut e = InboundEdge::new(s.clone(), Arc::new(App), "m.jkbase.test");
        assert!(!e.mailboxes, "off unless switched on");
        e.mailboxes = mailboxes;
        e.now = || NOW;
        Self(inbound_router(Arc::new(e)))
    }

    async fn send(&self, path: &str, body: Vec<u8>) -> (StatusCode, Bytes) {
        let req = Request::post(path).header("content-type", "application/json");
        let r = self.0.clone().oneshot(req.body(Body::from(body)).unwrap());
        let r = r.await.unwrap();
        (r.status(), to_bytes(r.into_body(), 1 << 16).await.unwrap())
    }

    async fn ask<T: DeserializeOwned>(&self, path: &str, req: &impl Serialize) -> T {
        let (code, body) = self.send(path, serde_json::to_vec(req).unwrap()).await;
        assert_eq!(code, StatusCode::OK);
        serde_json::from_slice(&body).unwrap()
    }

    async fn status(&self, path: &str, req: &impl Serialize) -> u16 {
        self.send(path, serde_json::to_vec(req).unwrap())
            .await
            .0
            .as_u16()
    }

    async fn rcpt(&self, recipient: &str) -> RcptResponse {
        let recipient = recipient.into();
        self.ask(PATH_INBOUND_RCPT, &RcptRequest { recipient })
            .await
    }

    async fn deliver(&self, in_id: &str, mailbox: MailboxTarget) -> DeliverResponse {
        let meta = DeliverMeta {
            in_id: in_id.into(),
            project_id: "a".into(),
            recipient: JO.into(),
            envelope_from: String::new(),
            auth_results: "mx; spf=none".into(),
            remote_ip: "192.0.2.1".into(),
            body_sha256: jkbase_common::mail_inbound::sha256_hex(b"hi"),
            mailbox: Some(mailbox),
            body_lost: false,
        };
        let body = [&serde_json::to_vec(&meta).unwrap()[..], b"\nhi"].concat();
        let (code, body) = self.send(PATH_INBOUND_DELIVER, body).await;
        assert_eq!(code, StatusCode::OK);
        serde_json::from_slice(&body).unwrap()
    }
}

fn reserving(recipients: Vec<AcceptedRecipient>, size: Option<u64>) -> InboundReserveRequest {
    InboundReserveRequest {
        in_id: "in_01".into(),
        recipients,
        size,
    }
}

const fn defer(reason: RcptDefer) -> InboundReserveResponse {
    InboundReserveResponse::Defer { reason }
}

#[tokio::test]
async fn from_rcpt_to_settled() {
    let (_d, s, jo) = one();
    let edge = Edge::new(&s, true);
    let max = s.get_quota("a").unwrap().mail_queued_bytes_max;
    let take = RcptResponse::Mailbox {
        project_id: "a".into(),
        tenant: "t1".into(),
        mailbox: target(&s, &jo),
        address: JO.into(),
        max_size: MAX_INBOUND_MESSAGE_BYTES,
        room: jo.quota_bytes,
        queued_bytes_max: max,
        mailbox_queued_bytes_max: max / 4,
    };
    assert_eq!(edge.rcpt("Postmaster+x@a.example").await, take);
    // Nobody's: the app's rule, which takes it.
    let r = edge.rcpt("info@a.example").await;
    assert!(matches!(r, RcptResponse::Accept { .. }), "{r:?}");
    let no = RcptResponse::Reject {
        reason: RcptReject::UnknownDomain,
    };
    assert_eq!(edge.rcpt("x@nobody.example").await, no);

    let mine = to(&s, &jo, &[JO]);
    let reserve = |to: Vec<_>, size| {
        let edge = &edge;
        async move {
            edge.ask::<InboundReserveResponse>(PATH_INBOUND_RESERVE, &reserving(to, size))
                .await
        }
    };
    // A mailbox made since `RCPT` answered for the app.
    let for_app = report("in_01", "a", &[JO]).recipients;
    assert_eq!(
        reserve(for_app.clone(), None).await,
        defer(RcptDefer::Unavailable)
    );
    let mixed = [mine.clone(), for_app].concat();
    assert_eq!(
        edge.status(PATH_INBOUND_RESERVE, &reserving(mixed, Some(2)))
            .await,
        409
    );
    assert_eq!(
        edge.status(PATH_INBOUND_RESERVE, &reserving(mine.clone(), None))
            .await,
        409
    );

    let release = InboundReleaseRequest {
        in_id: "in_01".into(),
        mailboxes: vec![target(&s, &jo)],
    };
    let copy = || s.mailbox_copy(&target(&s, &jo), "in_01").unwrap();
    assert_eq!(
        reserve(mine.clone(), Some(2)).await,
        InboundReserveResponse::Reserved
    );
    assert_eq!(edge.status(PATH_INBOUND_RELEASE, &release).await, 200);
    assert_eq!(copy(), None);
    assert_eq!(
        reserve(mine.clone(), Some(2)).await,
        InboundReserveResponse::Reserved
    );
    assert_eq!(
        edge.status(PATH_INBOUND_ACCEPTED, &reported("in_01", &mine))
            .await,
        200
    );
    assert_eq!(
        copy().unwrap().state,
        MailboxCopyState::Waiting { held: None }
    );

    let t = target(&s, &jo);
    let r = edge.deliver("in_01", t.clone()).await;
    assert!(matches!(r, DeliverResponse::Retry { .. }), "{r:?}");
    s.settle_mailbox_copy(&t, "in_01", MailboxCopyEnd::Delivered, NOW)
        .unwrap();
    assert_eq!(
        edge.deliver("in_01", t.clone()).await,
        DeliverResponse::Delivered
    );
    let r = edge.deliver("in_02", t.clone()).await;
    assert!(matches!(r, DeliverResponse::Hold { .. }), "{r:?}");
    s.delete_mailbox_plane("a", NOW).unwrap();
    assert_eq!(edge.deliver("in_02", t).await, DeliverResponse::Purged);
}

/// `451` or `452`, never a refusal: what can't be taken now.
#[tokio::test]
async fn deferred_at_rcpt() {
    let (_d, s, jo) = one();
    let edge = Edge::new(&s, true);
    let use_ = |used_bytes| {
        let u = MailboxUse {
            mailbox_id: jo.id.clone(),
            used_bytes,
            queued_bytes: 0,
        };
        s.note_mailbox_use(&target(&s, &jo).mbx_id, &[u], NOW)
            .unwrap();
    };
    let later = |reason| RcptResponse::Defer { reason };
    use_(jo.quota_bytes);
    assert_eq!(edge.rcpt(JO).await, later(RcptDefer::MailboxFull));
    use_(0);
    assert!(matches!(edge.rcpt(JO).await, RcptResponse::Mailbox { .. }));
    s.step_mailbox_plane(
        &s.mailbox_plane("a").unwrap().unwrap(),
        PlaneStep::Failed("x"),
    )
    .unwrap();
    assert_eq!(edge.rcpt(JO).await, later(RcptDefer::MailboxUnavailable));
}

/// Off: the app is asked as ever, a mailbox or not. What was accepted while it was on is neither
/// lost nor handed to the app.
#[tokio::test]
async fn switched_off() {
    let (_d, s, jo) = one();
    let edge = Edge::new(&s, false);
    let app = s.mail_inbound_rcpt(JO, NOW, &all).unwrap();
    assert!(matches!(app, RcptResponse::Accept { .. }));
    assert_eq!(edge.rcpt(JO).await, app);
    let for_app = report("in_01", "a", &[JO]);
    let r: InboundReserveResponse = edge
        .ask(
            PATH_INBOUND_RESERVE,
            &reserving(for_app.recipients.clone(), None),
        )
        .await;
    assert_eq!(r, InboundReserveResponse::Reserved);
    assert_eq!(edge.status(PATH_INBOUND_ACCEPTED, &for_app).await, 200);
    assert_eq!(s.list_mail_inbound("a", 9).unwrap().len(), 1);

    let mine = to(&s, &jo, &[JO]);
    let r: InboundReserveResponse = edge
        .ask(PATH_INBOUND_RESERVE, &reserving(mine.clone(), Some(2)))
        .await;
    assert_eq!(r, defer(RcptDefer::MailboxUnavailable));
    // It had its `250` before.
    assert_eq!(
        edge.status(PATH_INBOUND_ACCEPTED, &reported("in_02", &mine))
            .await,
        200
    );
    let t = target(&s, &jo);
    assert!(s.mailbox_copy(&t, "in_02").unwrap().is_some());
    let r = edge.deliver("in_02", t).await;
    assert!(matches!(r, DeliverResponse::Retry { .. }), "{r:?}");
}

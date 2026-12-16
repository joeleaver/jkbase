//! Attestation end to end on real sockets (loopback stands in for the bridge), and what
//! `authorize` accepts as a gateway sender: only a ticket from the book, once.

use super::*;
use crate::mail::edge::edge_router;
use crate::mail::peer::tests::send_with_fds;
use crate::store::test_support::mail_sender;
use crate::store::{Store, VmAllocation};
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use jkbase_common::mail_edge::{AuthorizeRequest, AuthorizeResponse, RefusalCode, Stream};
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use tower::ServiceExt;

const VM: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 7);

fn alloc(store: &Store, vm_id: &str, ip: Ipv4Addr) {
    store
        .save_vm_allocation(&VmAllocation {
            project_id: vm_id.into(),
            ip: ip.to_string(),
            tap_device: format!("tap-{vm_id}"),
            mac: "AA:FC:00:00:00:02".into(),
            host_id: String::new(),
            placement_epoch: 0,
        })
        .unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    st: Arc<EdgeState>,
    attest: PathBuf,
    listener: TcpListener,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("control.redb")).unwrap();
    let now = crate::auth::timestamp();
    mail_sender(&store, "a", "t1", "a.example.com", true, now);
    mail_sender(&store, "b", "t2", "b.example.com", true, now);
    alloc(&store, "a", VM);
    let st = Arc::new(EdgeState::new(
        store.clone(),
        "m.jkbase.test",
        Arc::new(tokio::sync::Notify::new()),
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let SocketAddr::V4(listen) = listener.local_addr().unwrap() else {
        panic!("v4")
    };
    let rules = PeerRules {
        listen,
        peers: (Ipv4Addr::new(127, 0, 0, 0), 8),
    };
    let attest = dir.path().join("edge.sock.attest");
    let ul = UnixListener::bind(&attest).unwrap();
    let server = tokio::spawn(serve_attest(ul, st.clone(), rules, |_| true));
    Fixture {
        _dir: dir,
        store,
        st,
        attest,
        listener,
        server,
    }
}

/// A submission connection from `src`: (accepted end, client end).
fn dial(l: &TcpListener, src: Ipv4Addr) -> (TcpStream, TcpStream) {
    let client = crate::mail::peer::tests::dial_from(src, l.local_addr().unwrap());
    (l.accept().unwrap().0, client)
}

/// What the edge does: one byte and the descriptor, then read the answer.
async fn ask(path: &Path, op: u8, fd: RawFd) -> AttestResponse {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut s = std::os::unix::net::UnixStream::connect(path).unwrap();
        send_with_fds(s.as_raw_fd(), op, &[fd]);
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        serde_json::from_slice(&out).unwrap()
    })
    .await
    .unwrap()
}

fn ticket_of(r: AttestResponse) -> String {
    match r {
        AttestResponse::Known {
            ticket: Some(t), ..
        } => t,
        other => panic!("no ticket: {other:?}"),
    }
}

fn send(ticket: Option<&str>) -> serde_json::Value {
    let req = AuthorizeRequest {
        key_secret: None,
        gateway_ticket: ticket.map(str::to_owned),
        stream: Stream::Transactional,
        from: "hi@a.example.com".into(),
        sender: None,
        recipients: vec!["x@d.example".into()],
        size: 1000,
        list: None,
        body_hash: None,
    };
    serde_json::to_value(req).unwrap()
}

async fn authorize(st: &Arc<EdgeState>, body: serde_json::Value) -> AuthorizeResponse {
    let resp = edge_router(st.clone())
        .oneshot(
            Request::post("/v1/authorize")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn refused(r: AuthorizeResponse) -> RefusalCode {
    match r {
        AuthorizeResponse::Refused(r) => r.code,
        AuthorizeResponse::Authorized(a) => panic!("authorized {a:?}"),
    }
}

#[tokio::test]
async fn an_attested_connection_names_its_project_and_its_ticket_sends_once() {
    let f = fixture();
    let (accepted, _client) = dial(&f.listener, VM);
    assert_eq!(
        ask(&f.attest, ATTEST_GATEWAY, accepted.as_raw_fd()).await,
        AttestResponse::Known {
            tenant_id: "t1".into(),
            project_id: "a".into(),
            ticket: None,
        }
    );
    let t = ticket_of(ask(&f.attest, ATTEST_TICKET, accepted.as_raw_fd()).await);
    match authorize(&f.st, send(Some(&t))).await {
        AuthorizeResponse::Authorized(a) => assert_eq!(a.project_id, "a"),
        r => panic!("{r:?}"),
    }
    // Single-use: the same ticket again, or one made up, is refused.
    assert_eq!(
        refused(authorize(&f.st, send(Some(&t))).await),
        RefusalCode::Unauthorized
    );
    assert_eq!(
        refused(authorize(&f.st, send(Some(&"0".repeat(64)))).await),
        RefusalCode::Unauthorized
    );
}

/// The edge's word for an address counts for nothing: a send naming one, with no key and no
/// ticket, has no sender (before attestation the server resolved `source_ip` and sent as `a`).
#[tokio::test]
async fn an_address_the_edge_reports_is_never_read() {
    let f = fixture();
    let mut body = send(None);
    body["source_ip"] = VM.to_string().into();
    assert_eq!(
        refused(authorize(&f.st, body).await),
        RefusalCode::Unauthorized
    );
    assert_eq!(f.store.list_vm_allocations().unwrap().len(), 1);
}

/// Anything but the accepted end of a live submission connection names nobody, and gets no ticket.
#[tokio::test]
async fn other_sockets_name_nobody() {
    let f = fixture();
    let (accepted, client) = dial(&f.listener, VM);
    assert_eq!(
        ask(&f.attest, ATTEST_TICKET, client.as_raw_fd()).await,
        AttestResponse::Unknown,
        "the client's end"
    );
    let stranger = Ipv4Addr::new(127, 0, 0, 9);
    let (other, _c) = dial(&f.listener, stranger);
    assert_eq!(
        ask(&f.attest, ATTEST_TICKET, other.as_raw_fd()).await,
        AttestResponse::Unknown,
        "an address no VM holds"
    );
    drop(client);
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(
        ask(&f.attest, ATTEST_TICKET, accepted.as_raw_fd()).await,
        AttestResponse::Unknown,
        "a connection whose VM has gone"
    );
    assert!(f.st.tickets.lock().unwrap().tickets.is_empty());
}

/// The ticket names the project the address had: if the address changes hands before the send,
/// the new holder didn't connect, and the send is refused.
#[tokio::test]
async fn a_ticket_is_bound_to_the_project_it_named() {
    let f = fixture();
    let (accepted, _client) = dial(&f.listener, VM);
    let t = ticket_of(ask(&f.attest, ATTEST_TICKET, accepted.as_raw_fd()).await);
    f.store.remove_vm_allocation("a").unwrap();
    alloc(&f.store, "b", VM);
    assert_eq!(
        refused(authorize(&f.st, send(Some(&t))).await),
        RefusalCode::Unauthorized
    );
}

#[test]
fn tickets_are_single_use_and_expire() {
    let peer = GatewayPeer {
        ip: IpAddr::V4(VM),
        tenant_id: "t1".into(),
        project_id: "a".into(),
    };
    let mut book = TicketBook::default();
    let t = book.issue(peer.clone(), 100).unwrap();
    assert_eq!(t.len(), 64);
    assert_eq!(book.redeem(&t, 101), Some(peer.clone()));
    assert_eq!(book.redeem(&t, 101), None, "used");
    let t = book.issue(peer.clone(), 100).unwrap();
    assert_eq!(book.redeem(&t, 100 + TICKET_TTL_SECS), None, "expired");
    for _ in 0..MAX_TICKETS {
        book.issue(peer.clone(), 200).unwrap();
    }
    assert!(
        book.issue(peer.clone(), 200).is_none(),
        "full of live tickets"
    );
    assert!(
        book.issue(peer, 200 + TICKET_TTL_SECS).is_some(),
        "expired ones make room"
    );
}

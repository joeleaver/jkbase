//! Attestation end to end on real sockets (loopback stands in for the bridge), and what
//! `authorize` accepts as a gateway sender: only a ticket from the book, once.

use super::*;
use crate::host_clock::HeldSince;
use crate::mail::edge::edge_router;
use crate::mail::peer::tests::send_with_fds;
use crate::store::test_support::mail_sender;
use crate::store::{Store, VmAllocation};
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use jkbase_common::mail_edge::{
    AuthorizeRequest, AuthorizeResponse, LetterRecipientResponse, PATH_LETTER_RECIPIENT,
    RefusalCode, Stream,
};
use jkbase_common::vm_role::VmRole;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tower::ServiceExt;

#[path = "attest_worker_tests.rs"]
mod worker;

const VM: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 7);

/// `vm_id` holds `ip`, allocated a minute ago (long before any test connection).
fn alloc(store: &Store, vm_id: &str, ip: Ipv4Addr) {
    alloc_at(store, vm_id, ip, stamp(60_000));
}

/// This host's clock (host id `""`, as the fixture's edge state), `ago_ms` ago.
fn stamp(ago_ms: u64) -> Option<HeldSince> {
    let mut s = HeldSince::now("");
    s.mono_ms = s.mono_ms.saturating_sub(ago_ms);
    Some(s)
}

fn alloc_at(store: &Store, vm_id: &str, ip: Ipv4Addr, held_since: Option<HeldSince>) {
    store
        .save_vm_allocation(&VmAllocation {
            project_id: vm_id.into(),
            ip: ip.to_string(),
            tap_device: format!("tap-{vm_id}"),
            mac: "AA:FC:00:00:00:02".into(),
            host_id: String::new(),
            placement_epoch: 0,
            held_since,
        })
        .unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    store: Store,
    st: Arc<EdgeState>,
    attest: PathBuf,
    listener: TcpListener,
    rules: PeerRules,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn fixture() -> Fixture {
    fixture_with(crate::mail::peer::FRESH, ATTEST_WORKERS)
}

/// A fixture whose sockets must have heard from their peer within `fresh`, served by `workers`.
fn fixture_with(fresh: Duration, workers: usize) -> Fixture {
    fixture_of(fresh, workers, false)
}

fn fixture_of(fresh: Duration, workers: usize, mailboxes: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("control.redb")).unwrap();
    let now = crate::auth::timestamp();
    mail_sender(&store, "a", "t1", "a.example.com", true, now);
    mail_sender(&store, "b", "t2", "b.example.com", true, now);
    alloc(&store, "a", VM);
    let st = Arc::new(
        EdgeState::new(
            store.clone(),
            "m.jkbase.test",
            Arc::new(tokio::sync::Notify::new()),
        )
        .with_mailboxes(mailboxes),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let SocketAddr::V4(listen) = listener.local_addr().unwrap() else {
        panic!("v4")
    };
    let rules = PeerRules {
        listen,
        peers: (Ipv4Addr::new(127, 0, 0, 0), 8),
        fresh,
    };
    let attest = dir.path().join("edge.sock.attest");
    let ul = std::os::unix::net::UnixListener::bind(&attest).unwrap();
    let server = tokio::spawn(serve_attest_on(ul, st.clone(), rules, |_| true, workers));
    Fixture {
        _dir: dir,
        store,
        st,
        attest,
        listener,
        rules,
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
        mail_from: None,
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
            role: VmRole::App,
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

/// The ticket names one holding of the address: `a` deleted and allocated anew on the same
/// address is a different VM, which didn't connect.
#[tokio::test]
async fn a_ticket_dies_with_the_allocation_it_named() {
    let f = fixture();
    let (accepted, _client) = dial(&f.listener, VM);
    let t = ticket_of(ask(&f.attest, ATTEST_TICKET, accepted.as_raw_fd()).await);
    f.store.remove_vm_allocation("a").unwrap();
    alloc_at(&f.store, "a", VM, stamp(30_000));
    assert_eq!(
        refused(authorize(&f.st, send(Some(&t))).await),
        RefusalCode::Unauthorized
    );
}

/// A socket kept open but silent (its VM may be gone, its address another's) names nobody, for
/// either op; once its peer speaks it is attested again.
#[tokio::test]
async fn a_socket_that_has_not_heard_from_its_peer_lately_names_nobody() {
    let f = fixture_with(Duration::from_millis(300), ATTEST_WORKERS);
    let (accepted, mut client) = dial(&f.listener, VM);
    tokio::time::sleep(Duration::from_millis(700)).await;
    for op in [ATTEST_GATEWAY, ATTEST_TICKET] {
        assert_eq!(
            ask(&f.attest, op, accepted.as_raw_fd()).await,
            AttestResponse::Unknown,
            "op {op}"
        );
    }
    client.write_all(b"EHLO vm\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    ticket_of(ask(&f.attest, ATTEST_TICKET, accepted.as_raw_fd()).await);
}

/// The address changed hands after the socket last heard from it: what it heard was the previous
/// holder, so the new one (`b`) is not named, for either op, though the socket is fresh.
#[tokio::test]
async fn a_socket_that_heard_only_from_the_previous_holder_names_nobody() {
    let f = fixture();
    let (accepted, mut client) = dial(&f.listener, VM);
    client.write_all(b"EHLO vm\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    f.store.remove_vm_allocation("a").unwrap();
    alloc_at(&f.store, "b", VM, stamp(0));
    for op in [ATTEST_GATEWAY, ATTEST_TICKET] {
        assert_eq!(
            ask(&f.attest, op, accepted.as_raw_fd()).await,
            AttestResponse::Unknown,
            "op {op}"
        );
    }
    assert!(f.st.tickets.lock().unwrap().tickets.is_empty());
}

#[test]
fn only_data_after_the_allocation_is_the_holders() {
    let since = 1_000_000;
    // Allocated a minute before the data: the holder's.
    assert!(heard_since(since, since + 60_000));
    // Heard from before (or within the slack of) the allocation: the previous holder's.
    assert!(!heard_since(since, since + HANDOVER_SLACK_MS));
    assert!(!heard_since(since, since - 2_500));
    // An earlier boot (0): anything this boot heard, past the first slack.
    assert!(heard_since(0, 5_000));
}

/// Another host's stamp (an HA move the leader wrote) can't be placed on this clock: the address
/// names nobody, though the socket is fresh and the row is the only one.
#[tokio::test]
async fn a_stamp_from_another_hosts_clock_names_nobody() {
    let f = fixture();
    let mut other = HeldSince::now("leader");
    other.mono_ms = other.mono_ms.saturating_sub(60_000);
    f.store.remove_vm_allocation("a").unwrap();
    alloc_at(&f.store, "a", VM, Some(other));
    let (accepted, _client) = dial(&f.listener, VM);
    assert_eq!(
        ask(&f.attest, ATTEST_TICKET, accepted.as_raw_fd()).await,
        AttestResponse::Unknown
    );
    // A row from before stamps: held since before this server started, so a fresh socket names it.
    f.store.remove_vm_allocation("a").unwrap();
    alloc_at(&f.store, "a", VM, None);
    tokio::time::sleep(Duration::from_millis(HANDOVER_SLACK_MS + 100)).await;
    let (accepted, _client) = dial(&f.listener, VM);
    ticket_of(ask(&f.attest, ATTEST_TICKET, accepted.as_raw_fd()).await);
}

/// Old data can't be made fresh by a clock step: the allocation is stamped by `allocate_vm` itself
/// after the data arrived, and both sides read the monotonic clock (on the wall clock, a step
/// forward between the two made the data look newer than the allocation).
#[tokio::test]
async fn data_from_before_a_real_allocation_names_nobody() {
    let f = fixture();
    let (accepted, mut client) = dial(&f.listener, VM);
    client.write_all(b"EHLO vm\r\n").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    f.store.remove_vm_allocation("a").unwrap();
    for retired in f.store.retired_slots("").unwrap() {
        let claimed = f.store.claim_retired(&retired, "").unwrap();
        f.store.release_slot(claimed.unwrap()).unwrap();
    }
    let slot = |o: u8| {
        (
            format!("tap{o}"),
            VM.to_string(),
            "AA:FC:00:00:00:02".to_string(),
        )
    };
    let (b, created) = f.store.allocate_vm("b", "", &slot).unwrap();
    assert!(created && b.ip == VM.to_string());
    assert_eq!(
        ask(&f.attest, ATTEST_TICKET, accepted.as_raw_fd()).await,
        AttestResponse::Unknown
    );
}

#[test]
fn tickets_are_single_use_and_expire() {
    let peer = GatewayPeer {
        ip: IpAddr::V4(VM),
        owner: GatewayOwner {
            tenant_id: "t1".into(),
            project_id: "a".into(),
            role: VmRole::App,
            held_since: None,
        },
    };
    let mut book = TicketBook::default();
    let t = book.issue(peer.clone(), 100).unwrap();
    assert_eq!(t.len(), 64);
    assert_eq!(book.redeem(&t, 101), Some(peer.clone()));
    assert_eq!(book.redeem(&t, 101), None, "used");
    let t = book.issue(peer.clone(), 100).unwrap();
    assert_eq!(book.redeem(&t, 100 + TICKET_TTL_SECS), None, "expired");
    let at = |i: usize| GatewayPeer {
        ip: IpAddr::V4(Ipv4Addr::from(
            0x0a00_0000 + i as u32 / MAX_TICKETS_PER_PEER as u32,
        )),
        ..peer.clone()
    };
    for i in 0..MAX_TICKETS {
        book.issue(at(i), 200).unwrap();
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

/// One address can't take the whole book: past its share it is refused, while another address
/// still gets tickets, and a redeemed one gives its slot back.
#[test]
fn one_address_holds_only_its_share_of_tickets() {
    let peer = |ip: Ipv4Addr| GatewayPeer {
        ip: IpAddr::V4(ip),
        owner: GatewayOwner {
            tenant_id: "t1".into(),
            project_id: "a".into(),
            role: VmRole::App,
            held_since: None,
        },
    };
    let other = Ipv4Addr::new(127, 0, 0, 8);
    let mut book = TicketBook::default();
    let held: Vec<String> = (0..MAX_TICKETS_PER_PEER)
        .map(|_| book.issue(peer(VM), 100).unwrap())
        .collect();
    assert!(book.issue(peer(VM), 100).is_none(), "its share is full");
    assert!(book.issue(peer(other), 100).is_some(), "others are not");
    assert!(book.redeem(&held[0], 101).is_some());
    assert!(book.issue(peer(VM), 101).is_some(), "a used one makes room");
    assert!(
        book.issue(peer(VM), 100 + TICKET_TTL_SECS).is_some(),
        "so do expired ones"
    );
}

/// A mail VM is nobody while mailboxes are switched off, at admission and for a ticket; switched
/// on, it is named as what it is, and its ticket admits a letter and nothing else.
#[tokio::test]
async fn a_mail_vm_is_named_only_once_mailboxes_are_on() {
    const MAIL: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 77);
    for on in [false, true] {
        let f = fixture_of(crate::mail::peer::FRESH, ATTEST_WORKERS, on);
        crate::store::test_support::mailbox(
            &f.store,
            "a",
            "t1",
            "jo@a.example.com",
            crate::auth::timestamp(),
        );
        alloc(&f.store, "a.mail", MAIL);
        let (accepted, _client) = dial(&f.listener, MAIL);
        for op in [ATTEST_GATEWAY, ATTEST_TICKET] {
            match ask(&f.attest, op, accepted.as_raw_fd()).await {
                AttestResponse::Known {
                    project_id, role, ..
                } => {
                    assert!(on);
                    assert_eq!((project_id.as_str(), role), ("a", VmRole::Mail));
                }
                other => assert!(!on && other == AttestResponse::Unknown, "{other:?}"),
            }
        }
        if !on {
            continue;
        }
        let ticket =
            || async { ticket_of(ask(&f.attest, ATTEST_TICKET, accepted.as_raw_fd()).await) };
        // As an edge that took it for an app's would ask.
        let r = authorize(&f.st, send(Some(&ticket().await))).await;
        assert_eq!(refused(r), RefusalCode::StreamUnavailable);
        let mut letter = send(Some(&ticket().await));
        letter["stream"] = "personal".into();
        letter["from"] = "jo@a.example.com".into();
        letter["mail_from"] = "jo@a.example.com".into();
        let r = authorize(&f.st, letter).await;
        assert!(matches!(r, AuthorizeResponse::Authorized(_)), "{r:?}");
    }
}

/// A socket that proves nothing names nobody. From an address a mail VM holds the answer is to
/// try again, not a refusal its server would return letters over.
#[tokio::test]
async fn a_stale_socket_from_a_mail_vm_is_told_to_come_back() {
    const MAIL: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 77);
    for (on, told) in [
        (true, AttestResponse::Unavailable),
        (false, AttestResponse::Unknown),
    ] {
        let f = fixture_of(Duration::ZERO, ATTEST_WORKERS, on);
        alloc(&f.store, "a.mail", MAIL);
        for (ip, want) in [(MAIL, &told), (VM, &AttestResponse::Unknown)] {
            let (accepted, _client) = dial(&f.listener, ip);
            // Older than "now" by the kernel's own clock.
            while crate::mail::peer::verify_peer(accepted.as_fd(), &f.rules).is_ok() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let got = ask(&f.attest, ATTEST_GATEWAY, accepted.as_raw_fd()).await;
            assert_eq!(&got, want, "{ip} {on}");
        }
    }
}

/// So is one that is fresh but whose data can't be shown to be the mail VM's, and any, while who
/// holds the address can't be read.
#[tokio::test]
async fn a_mail_vm_that_proves_nothing_is_told_to_come_back() {
    const MAIL: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 77);
    let f = fixture_of(crate::mail::peer::FRESH, ATTEST_WORKERS, true);
    let (accepted, _client) = dial(&f.listener, MAIL);
    let ops = [ATTEST_GATEWAY, ATTEST_TICKET];
    // Stamped after the data came, and by another host's clock.
    for held in [stamp(0), Some(HeldSince::now("leader"))] {
        alloc_at(&f.store, "a.mail", MAIL, held);
        for op in ops {
            let got = ask(&f.attest, op, accepted.as_raw_fd()).await;
            assert_eq!(got, AttestResponse::Unavailable, "op {op}");
        }
        f.store.remove_vm_allocation("a.mail").unwrap();
    }
    for on in [true, false] {
        let f = fixture_of(Duration::ZERO, ATTEST_WORKERS, on);
        crate::store::test_support::put_raw_vm_allocation(&f.store, "a.mail", b"{");
        let (accepted, _client) = dial(&f.listener, MAIL);
        while crate::mail::peer::verify_peer(accepted.as_fd(), &f.rules).is_ok() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let got = ask(&f.attest, ATTEST_GATEWAY, accepted.as_raw_fd()).await;
        let want = match on {
            true => AttestResponse::Unavailable,
            false => AttestResponse::Unknown,
        };
        assert_eq!(got, want, "{on}");
    }
}

/// Only a mail VM's ticket gets an answer about a recipient, once, and only while it holds its
/// address.
#[tokio::test]
async fn a_recipient_is_answered_to_its_projects_mail_vm() {
    const MAIL: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 77);
    let f = fixture_of(crate::mail::peer::FRESH, ATTEST_WORKERS, true);
    alloc(&f.store, "a.mail", MAIL);
    let (mail, _c1) = dial(&f.listener, MAIL);
    let (app, _c2) = dial(&f.listener, VM);
    let ticket =
        async |s: &TcpStream| ticket_of(ask(&f.attest, ATTEST_TICKET, s.as_raw_fd()).await);
    let ask = async |ticket: &str, to: &str| {
        let body = serde_json::json!({"gateway_ticket": ticket, "recipient": to});
        let req = Request::post(PATH_LETTER_RECIPIENT)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let r = edge_router(f.st.clone()).oneshot(req).await.unwrap();
        assert!(r.status().is_success());
        let b = r.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<LetterRecipientResponse>(&b).unwrap()
    };
    use LetterRecipientResponse::*;
    let t = ticket(&mail).await;
    assert_eq!(ask(&t, "x@example.org").await, Accepted);
    assert_eq!(ask(&t, "x@example.org").await, Unknown, "used");
    let t = ticket(&mail).await;
    assert!(matches!(ask(&t, "nobody").await, Refused { .. }));
    let t = ticket(&app).await;
    assert_eq!(ask(&t, "x@example.org").await, Unknown, "an app VM");
    let t = ticket(&mail).await;
    f.store.remove_vm_allocation("a.mail").unwrap();
    alloc(&f.store, "b.mail", MAIL);
    assert_eq!(ask(&t, "x@example.org").await, Unknown, "changed hands");
}

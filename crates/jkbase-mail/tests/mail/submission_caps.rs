//! SMTP submission's per-tenant caps, over real sockets against the real server side: what one
//! tenant's sessions (or VMs that can't send) can hold, and a session whose address changes owner.

use crate::common;

use std::collections::HashSet;
use std::net::IpAddr;
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::gateway::*;
use common::*;
use jkbase_common::mail_attest::AttestResponse;
use jkbase_common::mail_edge::*;
use jkbase_mail::api::{Pool, PoolLimits, SEND_POOL};
use jkbase_mail::policy::{PolicyClient, PolicyError};

/// A second address with no allocation.
const STRANGER2: &str = "127.0.0.7";

/// The real client, with attestations for some addresses slowed down (a loaded server).
struct SlowGateway {
    inner: Arc<dyn PolicyClient>,
    slow: HashSet<IpAddr>,
}

#[async_trait]
impl PolicyClient for SlowGateway {
    async fn key(&self, k: &str) -> Result<KeyResponse, PolicyError> {
        self.inner.key(k).await
    }
    async fn attest(&self, op: u8, sock: BorrowedFd<'_>) -> Result<AttestResponse, PolicyError> {
        // The peer as the server would read it, from (a copy of) the socket itself.
        let peer = sock
            .try_clone_to_owned()
            .map(std::net::TcpStream::from)
            .and_then(|s| s.peer_addr())
            .expect("an accepted TCP socket");
        if self.slow.contains(&peer.ip()) {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        self.inner.attest(op, sock).await
    }
    async fn authorize(&self, r: &AuthorizeRequest) -> Result<AuthorizeResponse, PolicyError> {
        self.inner.authorize(r).await
    }
    async fn release(&self, s: &str) -> Result<(), PolicyError> {
        self.inner.release(s).await
    }
    async fn check(&self, s: &str) -> Result<CheckResponse, PolicyError> {
        self.inner.check(s).await
    }
    async fn submitted_letter(
        &self,
        id: &str,
        to: &[String],
        pid: &str,
        message_id: Option<&str>,
    ) -> Result<(), PolicyError> {
        self.inner.submitted_letter(id, to, pid, message_id).await
    }
    async fn submitted(&self, s: &str, to: &str, p: &str) -> Result<(), PolicyError> {
        self.inner.submitted(s, to, p).await
    }
    async fn failed(&self, s: &str, to: Option<&str>, r: &str) -> Result<(), PolicyError> {
        self.inner.failed(s, to, r).await
    }
    async fn event(&self, e: &ProviderEvent) -> Result<EventOutcome, PolicyError> {
        self.inner.event(e).await
    }
    async fn health(&self) -> Result<(), PolicyError> {
        self.inner.health().await
    }
}

/// VMs whose projects can't send can't keep a sending VM out: once refused, an address is turned
/// away at accept, before a slot or a lookup. Sized so that without that, the two refused
/// addresses' reconnects (two lookups each, the key gate's per-source limit) would hold all four
/// slots while their slow lookups ran.
#[tokio::test]
async fn refused_addresses_do_not_retake_accept_slots() {
    let s = setup_opts(8, 32, 4, |st| {
        st.policy = Arc::new(SlowGateway {
            inner: st.policy.clone(),
            slow: [STRANGER, STRANGER2]
                .iter()
                .map(|a| a.parse().unwrap())
                .collect(),
        });
    })
    .await;
    for src in [STRANGER, STRANGER2] {
        let mut c = from(src, s.addr).await;
        assert_eq!(c.code().await, 554, "{src}: refused once, after its lookup");
    }
    let mut again = Vec::new();
    for src in [STRANGER, STRANGER, STRANGER2, STRANGER2] {
        again.push(from(src, s.addr).await);
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut app = from(APP, s.addr).await;
    assert_eq!(app.code().await, 220, "the sending VM gets a slot");
    for c in &mut again {
        let (code, text) = c.reply().await.unwrap();
        assert_eq!(code, 421, "{text}");
        assert!(text.contains("refused moments ago"), "{text}");
    }
}

/// A session holds its tenant's send-pool slot only from MAIL FROM to the end of DATA (or RSET):
/// with room for one transaction, a second idle session opens, waits its turn at MAIL, and then
/// sends.
#[tokio::test]
async fn a_send_pool_slot_is_held_per_transaction() {
    let s = setup_with(8, |st| {
        st.sends = Pool::new(PoolLimits {
            client_requests: 1,
            ..SEND_POOL
        });
    })
    .await;
    let mut a = from(APP, s.addr).await;
    a.hello().await;
    let mut b = from(SIBLING, s.addr).await;
    b.hello().await;
    assert_eq!(
        s.edge.state.sends.requests(),
        0,
        "idle sessions hold no slot"
    );
    assert_eq!(a.cmd("MAIL FROM:<app@acme.example>").await, 250);
    assert_eq!(s.edge.state.sends.requests(), 1);
    assert_eq!(
        b.cmd("MAIL FROM:<app@acme.example>").await,
        451,
        "the tenant's one transaction is in progress"
    );
    assert_eq!(a.cmd("RSET").await, 250);
    assert_eq!(s.edge.state.sends.requests(), 0, "RSET gives it back");
    let (code, text) = send(&mut b, &message("receipts@sibling.example", "")).await;
    assert_eq!(code, 250, "{text}");
    assert_eq!(
        s.edge.state.sends.requests(),
        0,
        "the end of DATA gives it back"
    );
    let (code, text) = send(&mut a, &message("receipts@acme.example", "")).await;
    assert_eq!(code, 250, "{text}");
}

/// A connection dropped in the middle of DATA gives the transaction's slot back, so the tenant's
/// next session can send.
#[tokio::test]
async fn a_send_pool_slot_comes_back_when_data_is_cut_off() {
    let s = setup_with(8, |st| {
        st.sends = Pool::new(PoolLimits {
            client_requests: 1,
            ..SEND_POOL
        });
    })
    .await;
    let mut a = from(APP, s.addr).await;
    a.hello().await;
    assert_eq!(a.cmd("MAIL FROM:<app@acme.example>").await, 250);
    assert_eq!(a.cmd("RCPT TO:<bob@example.org>").await, 250);
    assert_eq!(a.cmd("DATA").await, 354);
    a.send(b"Subject: half a message\r\n").await;
    assert_eq!(s.edge.state.sends.requests(), 1);
    drop(a);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while s.edge.state.sends.requests() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the dropped transaction kept its slot"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let mut b = from(SIBLING, s.addr).await;
    b.hello().await;
    let (code, text) = send(&mut b, &message("receipts@sibling.example", "")).await;
    assert_eq!(code, 250, "{text}");
}

/// A VM torn down mid-session and its address given to another project: the session's next
/// message is refused (it would be charged to the old tenant) and the session closed, with
/// nothing spooled and nothing reserved for the new owner. The re-attestation for the message's
/// ticket refuses it, before `authorize`; `submit`'s own give-back on a changed sender is the
/// second line behind it.
#[tokio::test]
async fn a_message_after_the_address_changes_owner_is_refused() {
    let s = setup().await;
    let mut c = from(APP, s.addr).await;
    c.hello().await;
    assert!(s.h.store.remove_vm_allocation(PROJECT).unwrap());
    alloc(&s.h.store, "p3", APP);
    assert_eq!(c.cmd("MAIL FROM:<app@other.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<bob@example.org>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(format!("{}.\r\n", message("receipts@other.example", "")).as_bytes())
        .await;
    let (code, text) = c.reply().await.unwrap();
    assert_eq!(code, 421, "{text}");
    assert!(c.closed().await, "the session is closed");
    assert!(
        s.edge.spool.all().await.unwrap().is_empty(),
        "nothing spooled"
    );
    let o = s.h.store.get_mail_outbound("p3").unwrap().unwrap();
    let reserved =
        s.h.store
            .mail_window_counts(&o.mail_id, Stream::Transactional, now())
            .unwrap()
            .1;
    assert_eq!(reserved, 0, "nothing was reserved for the new owner");
    // The new owner submits in a session of its own.
    let mut fresh = from(APP, s.addr).await;
    fresh.hello().await;
    let (code, text) = send(&mut fresh, &message("receipts@other.example", "")).await;
    assert_eq!(code, 250, "{text}");
}

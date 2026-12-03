//! Unit tests for [`super`]: the grant/revoke bookkeeping, and — against the real egress
//! proxy on loopback — that a revoke resets the peer's open connections and refuses new ones.

use super::*;
use crate::egress::{EgressConfig, serve};
use std::io::ErrorKind;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

fn lo() -> IpAddr {
    "127.0.0.1".parse().unwrap()
}

#[test]
fn only_a_granted_peer_is_admitted_and_revoke_cancels_its_connections() {
    let reg = PeerRegistry::new();
    assert!(reg.admit_ip(lo()).is_none(), "no grant, no connection");
    reg.grant(lo());
    let a = reg.admit_ip(lo()).unwrap();
    let b = reg.admit_ip(lo()).unwrap();
    assert_eq!(reg.live(lo()), 2);
    reg.revoke(lo());
    assert!(a.is_revoked() && b.is_revoked());
    assert!(reg.admit_ip(lo()).is_none(), "revoked: refused until re-granted");
    assert_eq!(reg.live(lo()), 2, "live until the tasks actually end");
    drop((a, b));
    assert_eq!(reg.live(lo()), 0);
    assert!(reg.lock().is_empty(), "nothing kept for an ungranted, idle peer");

    // A re-grant is fresh: its connections are not tied to the old grant's revoke.
    reg.grant(lo());
    let c = reg.admit_ip(lo()).unwrap();
    assert!(!c.is_revoked());
}

#[test]
fn a_regrant_cancels_any_connection_of_the_previous_grant() {
    let reg = PeerRegistry::new();
    reg.grant(lo());
    let old = reg.admit_ip(lo()).unwrap();
    reg.grant(lo());
    assert!(old.is_revoked());
    assert!(!reg.admit_ip(lo()).unwrap().is_revoked());
}

async fn gated_proxy(reg: &Arc<PeerRegistry>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = EgressConfig::with_default_allowlist().with_peers(Arc::clone(reg));
    tokio::spawn(serve(listener, Arc::new(cfg)));
    addr
}

async fn wait_live(reg: &PeerRegistry, n: usize) {
    for _ in 0..500 {
        if reg.live(lo()) == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("live connections never reached {n} (now {})", reg.live(lo()));
}

/// Whether the proxy has closed `c`: `Some(true)` reset, `Some(false)` FIN, `None` still open.
async fn closed(c: &mut TcpStream, within: Duration) -> Option<bool> {
    let mut buf = [0u8; 1];
    match tokio::time::timeout(within, c.read(&mut buf)).await {
        Err(_) => None,
        Ok(Ok(0)) => Some(false),
        Ok(Ok(_)) => panic!("the proxy sent data before a request head"),
        Ok(Err(e)) => {
            assert_eq!(e.kind(), ErrorKind::ConnectionReset, "{e}");
            Some(true)
        }
    }
}

#[tokio::test]
async fn a_revoke_resets_the_peers_open_proxy_connections() {
    let reg = PeerRegistry::new();
    reg.grant(lo());
    let addr = gated_proxy(&reg).await;
    // Sends no head: on its own the proxy would hold this for HEAD_TIMEOUT (20 s).
    let mut c = TcpStream::connect(addr).await.unwrap();
    wait_live(&reg, 1).await;
    assert_eq!(closed(&mut c, Duration::from_millis(200)).await, None);

    reg.revoke(lo());
    assert_eq!(
        closed(&mut c, Duration::from_secs(5)).await,
        Some(true),
        "reset at once (an RST: no unsent bytes left to retransmit to the IP's next holder)"
    );
    wait_live(&reg, 0).await;
}

#[tokio::test]
async fn an_unleased_peer_is_refused_and_a_new_lease_never_sees_the_old_connection() {
    let reg = PeerRegistry::new();
    let addr = gated_proxy(&reg).await;
    let mut refused = TcpStream::connect(addr).await.unwrap();
    assert_eq!(
        closed(&mut refused, Duration::from_secs(5)).await,
        Some(false),
        "refused at accept, well before the 20 s head timeout"
    );

    // Lease 1 opens a connection; its lease ends; lease 2 takes the same IP.
    reg.grant(lo());
    let mut old = TcpStream::connect(addr).await.unwrap();
    wait_live(&reg, 1).await;
    reg.revoke(lo());
    let mut between = TcpStream::connect(addr).await.unwrap();
    assert_eq!(
        closed(&mut between, Duration::from_secs(5)).await,
        Some(false),
        "between leases the IP is refused"
    );
    wait_live(&reg, 0).await;
    reg.grant(lo());
    let mut new = TcpStream::connect(addr).await.unwrap();
    wait_live(&reg, 1).await;
    assert_eq!(closed(&mut old, Duration::from_secs(5)).await, Some(true));
    assert_eq!(
        closed(&mut new, Duration::from_millis(200)).await,
        None,
        "the new holder's own connection is served"
    );
    assert_eq!(reg.live(lo()), 1, "the old connection is gone, not carried over");
}

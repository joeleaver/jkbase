//! Which build-network peers the egress proxies serve, and the kill switch for a peer's
//! connections when its lease ends.
//!
//! A build slot's guest IP/MAC is reused by the next lease, which may be another (hostile)
//! tenant's build. A proxy connection still open from the previous holder would then have
//! its retransmits and FIN delivered to the new holder, who can ACK them: the JKBUILD chain
//! filters on source + port only, so nothing at the network layer tells the two apart. So a
//! slot's identity must be fully dead at the proxy before the slot is reused:
//!
//! - the proxies serve only peers that hold a lease ([`PeerRegistry::grant`]); anything else
//!   is refused at accept, so a released IP can't open new connections until re-granted;
//! - [`PeerRegistry::revoke`] cancels every connection admitted under that grant, and each
//!   closes with an RST (SO_LINGER 0), so no unsent bytes of the old holder's stream are
//!   left in the kernel to be retransmitted to the new one;
//! - the slot pool skips a free slot whose IP still has a live connection
//!   ([`PeerRegistry::live`]), so even the sync `Drop` path, which can't wait for the
//!   cancelled tasks, never hands out an IP with an old connection still attached;
//! - what the registry can't see — a connection still in a listener's accept backlog, or a
//!   socket closed just before the release and orphaned with unacked data — the lease's
//!   release destroys at the kernel (`ss -K dst <ip>`, `build_orchestrator::lease`).

use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[derive(Default)]
struct Peer {
    /// The current grant; cancelled + cleared on revoke. `None` = refuse new connections.
    grant: Option<CancellationToken>,
    /// Connections admitted (under any grant) whose task hasn't finished yet.
    live: usize,
}

/// The build-network peers the egress proxies may serve, shared by the slot pool
/// (`BuildNet`) and the proxies it fronts.
#[derive(Default)]
pub struct PeerRegistry {
    peers: Mutex<HashMap<IpAddr, Peer>>,
}

impl PeerRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, Peer>> {
        self.peers.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Let `ip` open proxy connections (a lease on its slot began). A fresh grant: any
    /// earlier one's connections stay cancelled.
    pub fn grant(&self, ip: IpAddr) {
        let mut peers = self.lock();
        let peer = peers.entry(ip).or_default();
        if let Some(old) = peer.grant.replace(CancellationToken::new()) {
            old.cancel();
        }
    }

    /// End `ip`'s grant: refuse its new connections and abort every open one.
    /// Synchronous, so the lease's `Drop` safety net can call it.
    pub fn revoke(&self, ip: IpAddr) {
        let mut peers = self.lock();
        if let Some(peer) = peers.get_mut(&ip) {
            if let Some(grant) = peer.grant.take() {
                grant.cancel();
            }
            if peer.live == 0 {
                peers.remove(&ip);
            }
        }
    }

    /// Connections from `ip` whose task is still running — even cancelled ones that haven't
    /// closed yet. The slot pool reuses an IP only at zero.
    pub fn live(&self, ip: IpAddr) -> usize {
        self.lock().get(&ip).map_or(0, |p| p.live)
    }

    /// Admit one connection from `ip` if it holds a grant. The check and the count are one
    /// critical section with [`PeerRegistry::revoke`], so a connection is either cancelled
    /// by the revoke or refused — never admitted under a grant already ended.
    pub fn admit_ip(self: &Arc<Self>, ip: IpAddr) -> Option<ConnGuard> {
        let mut peers = self.lock();
        let peer = peers.get_mut(&ip)?;
        let cancel = peer.grant.as_ref()?.clone();
        peer.live += 1;
        Some(ConnGuard {
            registry: Arc::clone(self),
            ip,
            cancel,
        })
    }

    /// [`PeerRegistry::admit_ip`] for an accepted proxy connection, keeping a duplicate of
    /// its socket so a revoke can reset it. `None` = refuse it (no grant, or the dup failed:
    /// a connection we couldn't reset is one we don't serve).
    pub fn admit(self: &Arc<Self>, stream: &TcpStream) -> Option<Admitted> {
        let ip = stream.peer_addr().ok()?.ip().to_canonical();
        let guard = self.admit_ip(ip)?;
        match stream.as_fd().try_clone_to_owned() {
            Ok(fd) => Some(Admitted { guard, fd }),
            Err(e) => {
                warn!(%ip, error = %e, "egress: could not dup a peer socket; refusing it");
                None
            }
        }
    }
}

/// One admitted connection's place in the live count; released when the task ends.
pub struct ConnGuard {
    registry: Arc<PeerRegistry>,
    ip: IpAddr,
    cancel: CancellationToken,
}

impl ConnGuard {
    /// Resolves when the grant this connection was admitted under is revoked.
    pub async fn revoked(&self) {
        self.cancel.cancelled().await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn is_revoked(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut peers = self.registry.lock();
        if let Some(peer) = peers.get_mut(&self.ip) {
            peer.live = peer.live.saturating_sub(1);
            if peer.live == 0 && peer.grant.is_none() {
                peers.remove(&self.ip);
            }
        }
    }
}

/// An admitted proxy connection: its guard plus a dup of the client socket.
pub struct Admitted {
    guard: ConnGuard,
    fd: OwnedFd,
}

impl Admitted {
    /// Drive `conn` (the connection's whole handling, which owns the client socket) until it
    /// finishes or the peer's grant is revoked. On revoke the socket is set to SO_LINGER 0
    /// before `conn` drops, so its close is an RST that discards unsent data — nothing of
    /// this connection is retransmitted to whoever holds the IP next. The dup keeps the fd
    /// number from being reused under us while we set it.
    pub async fn run(self, conn: impl Future<Output = ()>) {
        let Admitted { guard, fd } = self;
        // Boxed, not stack-pinned, so the explicit drop below really drops it.
        let mut conn = Box::pin(conn);
        tokio::select! {
            () = &mut conn => {}
            () = guard.revoked() => {
                if let Err(e) = socket2::SockRef::from(&fd).set_linger(Some(Duration::ZERO)) {
                    warn!(ip = %guard.ip, error = %e, "egress: SO_LINGER 0 on a revoked peer failed");
                }
            }
        }
        // Order: the connection (and its socket fd) first, then the dup (the last close, so
        // the RST goes out now), then the guard — the IP counts as live until the socket
        // is really gone.
        drop(conn);
        drop(fd);
        drop(guard);
    }
}

#[cfg(test)]
#[path = "peers_tests.rs"]
mod tests;

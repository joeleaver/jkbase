//! The server's side of submission attestation (`jkbase_common::mail_attest`): who is on the
//! socket the edge hands over, read from the socket itself ([`super::peer`]), and the tickets a
//! keyless gateway send must present at `authorize`.
//!
//! **Tickets** are 256 random bits, kept in memory only (a restart forgets them: the edge asks for
//! one per message, right before `authorize`), single-use, [`TICKET_TTL_SECS`] long, and bound to
//! the attested address and the project it named. `authorize` takes its ticket out of the book
//! before anything else and resolves the address again in its own transaction; a project that
//! differs from the ticket's (the VM replaced, its address reused) is refused.
//!
//! What this closes: a compromised edge can no longer send as, spend the caps of, or pause the
//! streams of a project with no live connection on the listener, nor ask which project holds an
//! address. What it can't: the edge still sees the plaintext of connected sessions, can send
//! what it likes inside them, and holds the provider send credential.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::os::fd::{AsFd, AsRawFd};
use std::sync::Arc;
use std::time::Duration;

use argon2::password_hash::rand_core::{OsRng, RngCore};
use jkbase_common::mail_attest::{ATTEST_GATEWAY, ATTEST_TICKET, AttestResponse, TICKET_TTL_SECS};
use tokio::io::{AsyncWriteExt, Interest};
use tokio::net::{UnixListener, UnixStream};

use super::edge::EdgeState;
use super::peer::{PeerRules, recv_with_fds, verify_peer};
use crate::store::GatewayPeer;

/// Tickets outstanding at once: far above what the edge's 512 sessions ask for (one per message,
/// each used within seconds); past it, expired ones go first, then the ask is `Unavailable`.
const MAX_TICKETS: usize = 4096;
/// One exchange, start to end: a stuck or slow edge can't hold a connection.
const ATTEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Attestations served at once (the edge's connects and DATAs, a few at a time).
const MAX_ATTEST_CONNECTIONS: usize = 64;

struct Ticket {
    peer: GatewayPeer,
    expires: u64,
}

#[derive(Default)]
pub struct TicketBook {
    tickets: HashMap<String, Ticket>,
}

impl TicketBook {
    /// A fresh ticket for `peer`, or `None` while the book is full of live ones.
    pub fn issue(&mut self, peer: GatewayPeer, now: u64) -> Option<String> {
        if self.tickets.len() >= MAX_TICKETS {
            self.tickets.retain(|_, t| t.expires > now);
            if self.tickets.len() >= MAX_TICKETS {
                return None;
            }
        }
        let mut b = [0u8; 32];
        OsRng.fill_bytes(&mut b);
        let id: String = b.iter().map(|x| format!("{x:02x}")).collect();
        self.tickets.insert(
            id.clone(),
            Ticket {
                peer,
                expires: now + TICKET_TTL_SECS,
            },
        );
        Some(id)
    }

    /// The peer a ticket was issued for, once: the ticket is gone after this, used or expired.
    pub fn redeem(&mut self, ticket: &str, now: u64) -> Option<GatewayPeer> {
        let t = self.tickets.remove(ticket)?;
        (t.expires > now).then_some(t.peer)
    }
}

/// Read the op and the one descriptor, within the deadline.
async fn receive(stream: &UnixStream) -> io::Result<Option<(u8, Vec<std::os::fd::OwnedFd>)>> {
    loop {
        stream.readable().await?;
        match stream.try_io(Interest::READABLE, || recv_with_fds(stream.as_raw_fd())) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            r => return r,
        }
    }
}

/// One attestation: read the socket the edge passed, close our copy, answer for its peer.
pub async fn handle_attest(mut stream: UnixStream, st: Arc<EdgeState>, rules: PeerRules) {
    let got = match tokio::time::timeout(ATTEST_TIMEOUT, receive(&stream)).await {
        Ok(Ok(Some(v))) => v,
        Ok(Ok(None)) => return,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "mail attest: unreadable request");
            return;
        }
        Err(_) => return,
    };
    let (op, fds) = got;
    let verdict = match (op, fds.as_slice()) {
        (ATTEST_GATEWAY | ATTEST_TICKET, [fd]) => verify_peer(fd.as_fd(), &rules),
        _ => {
            tracing::warn!(op, fds = fds.len(), "mail attest: malformed request");
            return;
        }
    };
    // Our copy of the tenant's connection goes now, before any lookup.
    drop(fds);
    let answer = match verdict {
        Err(why) => {
            // A client gone since accept is routine; anything else is an edge passing what it
            // shouldn't.
            tracing::warn!(?why, "mail attest: not a live submission connection");
            AttestResponse::Unknown
        }
        Ok(ip) => answer_for(&st, IpAddr::V4(ip), op == ATTEST_TICKET).await,
    };
    let body = serde_json::to_vec(&answer).expect("attest response serializes");
    let write = async {
        stream.write_all(&body).await?;
        stream.shutdown().await
    };
    let _ = tokio::time::timeout(ATTEST_TIMEOUT, write).await;
}

async fn answer_for(st: &Arc<EdgeState>, ip: IpAddr, ticket: bool) -> AttestResponse {
    // Admission asks whether the project can send now; a message's ticket only who it is, so the
    // gate can say why it can't (paused: try later; not approved: don't).
    let s = st.clone();
    let found = tokio::task::spawn_blocking(move || match ticket {
        false => s.store.mail_gateway_sender(ip, &s.host_id),
        true => s.store.mail_gateway_owner(ip, &s.host_id),
    });
    let sender = match found.await {
        Ok(Ok(Some(k))) => k,
        Ok(Ok(None)) => return AttestResponse::Unknown,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "mail attest: gateway lookup failed");
            return AttestResponse::Unavailable;
        }
        Err(e) => {
            tracing::error!(error = %e, "mail attest: gateway lookup panicked");
            return AttestResponse::Unavailable;
        }
    };
    let ticket = if ticket {
        let peer = GatewayPeer {
            ip,
            tenant_id: sender.tenant_id.clone(),
            project_id: sender.project_id.clone(),
        };
        let issued = st
            .tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .issue(peer, (st.now)());
        match issued {
            Some(t) => Some(t),
            None => return AttestResponse::Unavailable,
        }
    } else {
        None
    };
    AttestResponse::Known {
        tenant_id: sender.tenant_id,
        project_id: sender.project_id,
        ticket,
    }
}

/// Accept forever on the attestation socket, serving connections `admit` lets in (jkbase-server
/// passes its `SO_PEERCRED` check of the edge uid, as for the edge socket).
pub async fn serve_attest(
    listener: UnixListener,
    st: Arc<EdgeState>,
    rules: PeerRules,
    admit: impl Fn(&UnixStream) -> bool,
) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_ATTEST_CONNECTIONS));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else {
            return;
        };
        let stream = match listener.accept().await {
            Ok((s, _)) => s,
            Err(e) => {
                tracing::error!(error = %e, "mail attest socket accept failed");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if !admit(&stream) {
            tracing::warn!("mail attest socket: refused a connection from the wrong uid");
            continue;
        }
        let st = st.clone();
        tokio::spawn(async move {
            let _slot = slot;
            handle_attest(stream, st, rules).await;
        });
    }
}

#[cfg(test)]
#[path = "attest_tests.rs"]
mod tests;

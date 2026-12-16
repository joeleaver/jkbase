//! The server's side of submission attestation (`jkbase_common::mail_attest`): who is on the
//! socket the edge hands over, read from the socket itself ([`super::peer`]), and the tickets a
//! keyless gateway send must present at `authorize`.
//!
//! **Who is on the socket** is the allocation that holds the peer address now, and only if the
//! socket has heard from that allocation: it received data within [`PeerRules::fresh`]
//! ([`super::peer`]), and that data arrived after the allocation took the address
//! ([`heard_since`]). A VM's address is freed only once its Firecracker is reaped (teardown), so
//! data after the current holder's `allocated_ms` is the current holder's. Without this, a socket
//! the edge kept from a deleted VM (still `ESTABLISHED`: nobody wrote to it) would be read as
//! whichever project's VM took the address next. Both ops ([`ATTEST_GATEWAY`] at accept,
//! [`ATTEST_TICKET`] as a body ends) apply the rule: admission names a project too.
//!
//! **Tickets** are 256 random bits, kept in memory only (a restart forgets them: the edge asks for
//! one per message), single-use, [`TICKET_TTL_SECS`] long, and bound to the attested address and
//! the allocation that held it ([`GatewayOwner`]: project and `allocated_ms`). `authorize` takes
//! its ticket out of the book before anything else and resolves the address again in its own
//! transaction; any other holder than the ticket's, the same project allocated anew included, is
//! refused. One address holds at most [`MAX_TICKETS_PER_PEER`], so one live socket can't fill the
//! book that every project's gateway sends share.
//!
//! **Off the runtime.** Everything that touches a descriptor the edge passed runs on
//! [`ATTEST_WORKERS`] dedicated threads, never a tokio worker: closing our copy can block for as
//! long as the edge's `SO_LINGER` says (a socket with unsent data, the edge's copy closed first:
//! the close is ours and waits, whatever `O_NONBLOCK` says), and so can `recvmsg` and closing the
//! Unix stream (the kernel closes a descriptor that didn't fit, or that sits unread in the stream,
//! in our thread). We never change options on the passed socket (they are the edge's too). The
//! accept loop takes a worker slot before it accepts, so a hostile edge can pin every worker and
//! stall attestation (mail submission) and nothing else; past that, connections wait in the
//! listen backlog and the edge's own deadline answers `421`. Detached threads: a stuck close
//! never holds up the runtime's shutdown (a zero-bounce upgrade).
//!
//! What this closes: a compromised edge can no longer send as, spend the caps of, or pause the
//! streams of a project with no live connection on the listener, nor ask which project holds an
//! address. What it can't: the edge still sees the plaintext of connected sessions, can send
//! what it likes inside them, and holds the provider send credential.

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::IpAddr;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use argon2::password_hash::rand_core::{OsRng, RngCore};
use jkbase_common::mail_attest::{ATTEST_GATEWAY, ATTEST_TICKET, AttestResponse, TICKET_TTL_SECS};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::edge::EdgeState;
use super::peer::{Peer, PeerRules, recv_with_fds, verify_peer};
use crate::store::{GatewayOwner, GatewayPeer};

/// Tickets outstanding at once: far above what the edge's 512 sessions ask for (one per message);
/// past it, expired ones go first, then the ask is `Unavailable`.
const MAX_TICKETS: usize = 4096;
/// Tickets one address may hold at once: a VM's sessions each hold one per message in flight.
const MAX_TICKETS_PER_PEER: usize = 32;
/// Each read and each write of one exchange: a stuck or slow edge can't hold a worker long (a
/// lingering close can, and is bounded by the worker count instead).
const ATTEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Attestations in flight at once, each on its own dedicated thread.
const ATTEST_WORKERS: usize = 64;
/// How long after its allocation took the address a socket's data must have arrived: absorbs the
/// kernel's jiffy-grained `tcpi_last_data_recv`. A VM takes seconds to boot after it's allocated.
const HANDOVER_SLACK_MS: u64 = 1000;

struct Ticket {
    peer: GatewayPeer,
    expires: u64,
}

#[derive(Default)]
pub struct TicketBook {
    tickets: HashMap<String, Ticket>,
    /// Tickets outstanding per address.
    per_peer: HashMap<IpAddr, usize>,
}

impl TicketBook {
    /// A fresh ticket for `peer`, or `None` while the book, or `peer`'s address's share of it, is
    /// full of live ones.
    pub fn issue(&mut self, peer: GatewayPeer, now: u64) -> Option<String> {
        if self.full_for(peer.ip) {
            self.tickets.retain(|_, t| t.expires > now);
            self.per_peer.clear();
            for t in self.tickets.values() {
                *self.per_peer.entry(t.peer.ip).or_default() += 1;
            }
            if self.full_for(peer.ip) {
                return None;
            }
        }
        let mut b = [0u8; 32];
        OsRng.fill_bytes(&mut b);
        let id: String = b.iter().map(|x| format!("{x:02x}")).collect();
        *self.per_peer.entry(peer.ip).or_default() += 1;
        self.tickets.insert(
            id.clone(),
            Ticket {
                peer,
                expires: now + TICKET_TTL_SECS,
            },
        );
        Some(id)
    }

    fn full_for(&self, ip: IpAddr) -> bool {
        self.tickets.len() >= MAX_TICKETS
            || self.per_peer.get(&ip).copied().unwrap_or(0) >= MAX_TICKETS_PER_PEER
    }

    /// The peer a ticket was issued for, once: the ticket is gone after this, used or expired.
    pub fn redeem(&mut self, ticket: &str, now: u64) -> Option<GatewayPeer> {
        let t = self.tickets.remove(ticket)?;
        if let Some(n) = self.per_peer.get_mut(&t.peer.ip) {
            *n -= 1;
            if *n == 0 {
                self.per_peer.remove(&t.peer.ip);
            }
        }
        (t.expires > now).then_some(t.peer)
    }
}

/// Whether a socket that last received data `idle_ms` before `now_ms` heard from the allocation
/// that took the address at `allocated_ms`, not from the one before it. Fails closed on a clock
/// stepped back (the data looks older than the allocation). A row from before the stamp (0) has
/// held its address since before this binary ran, so any socket fresh enough heard from it.
pub fn heard_since(allocated_ms: u64, now_ms: u64, idle_ms: u32) -> bool {
    now_ms.saturating_sub(u64::from(idle_ms)) > allocated_ms.saturating_add(HANDOVER_SLACK_MS)
}

/// One attestation, on a worker thread: read the op and the socket the edge passed, close our
/// copy, answer for its peer.
fn handle_attest(stream: StdUnixStream, st: &EdgeState, rules: &PeerRules) {
    let timeouts = stream
        .set_nonblocking(false)
        .and_then(|()| stream.set_read_timeout(Some(ATTEST_TIMEOUT)))
        .and_then(|()| stream.set_write_timeout(Some(ATTEST_TIMEOUT)));
    if let Err(e) = timeouts {
        tracing::warn!(error = %e, "mail attest: socket setup failed");
        return;
    }
    let (op, fds) = match recv_with_fds(stream.as_raw_fd()) {
        Ok(Some(v)) => v,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(error = %e, "mail attest: unreadable request");
            return;
        }
    };
    let verdict = match (op, fds.as_slice()) {
        (ATTEST_GATEWAY | ATTEST_TICKET, [fd]) => verify_peer(fd.as_fd(), rules),
        _ => {
            tracing::warn!(op, fds = fds.len(), "mail attest: malformed request");
            return;
        }
    };
    // Our copy of the tenant's connection goes now, before any lookup (this close may linger).
    drop(fds);
    let answer = match verdict {
        Err(why) => {
            // A client gone since accept is routine; anything else is an edge passing what it
            // shouldn't.
            tracing::warn!(?why, "mail attest: not a live submission connection");
            AttestResponse::Unknown
        }
        Ok(peer) => answer_for(st, peer, op == ATTEST_TICKET, crate::auth::timestamp_ms()),
    };
    let body = serde_json::to_vec(&answer).expect("attest response serializes");
    let _ = (&stream)
        .write_all(&body)
        .and_then(|()| stream.shutdown(std::net::Shutdown::Write));
}

fn answer_for(st: &EdgeState, peer: Peer, ticket: bool, now_ms: u64) -> AttestResponse {
    let ip = IpAddr::V4(peer.ip);
    // Admission asks whether the project can send now; a message's ticket only who it is, so the
    // gate can say why it can't (paused: try later; not approved: don't).
    let found = match ticket {
        false => st.store.mail_gateway_sender(ip, &st.host_id),
        true => st.store.mail_gateway_owner(ip, &st.host_id),
    };
    let owner: GatewayOwner = match found {
        Ok(Some(o)) => o,
        Ok(None) => return AttestResponse::Unknown,
        Err(e) => {
            tracing::error!(error = %e, "mail attest: gateway lookup failed");
            return AttestResponse::Unavailable;
        }
    };
    if !heard_since(owner.allocated_ms, now_ms, peer.idle_ms) {
        tracing::warn!(
            %ip,
            idle_ms = peer.idle_ms,
            "mail attest: the socket last heard from its address before the current holder took it"
        );
        return AttestResponse::Unknown;
    }
    let ticket = if ticket {
        let issued = st.tickets.lock().unwrap_or_else(|e| e.into_inner()).issue(
            GatewayPeer {
                ip,
                owner: owner.clone(),
            },
            (st.now)(),
        );
        match issued {
            Some(t) => Some(t),
            None => return AttestResponse::Unavailable,
        }
    } else {
        None
    };
    AttestResponse::Known {
        tenant_id: owner.tenant_id,
        project_id: owner.project_id,
        ticket,
    }
}

/// One accepted connection for a worker. Its slot goes back when the job is dropped, i.e. once
/// every descriptor it carried has been closed.
struct Job {
    stream: StdUnixStream,
    admitted: bool,
    _slot: OwnedSemaphorePermit,
}

/// Start `n` detached worker threads serving jobs from one queue.
fn start_workers(n: usize, st: Arc<EdgeState>, rules: PeerRules) -> io::Result<SyncSender<Job>> {
    let (tx, rx) = sync_channel::<Job>(n);
    let rx = Arc::new(Mutex::new(rx));
    for i in 0..n {
        let (rx, st) = (rx.clone(), st.clone());
        std::thread::Builder::new()
            .name(format!("mail-attest-{i}"))
            .spawn(move || work(&rx, &st, &rules))?;
    }
    Ok(tx)
}

fn work(rx: &Mutex<Receiver<Job>>, st: &EdgeState, rules: &PeerRules) {
    loop {
        let job = match rx.lock().unwrap_or_else(|e| e.into_inner()).recv() {
            Ok(job) => job,
            Err(_) => return,
        };
        // A panic loses one answer, never the worker (nor its slot: the job drops as it unwinds).
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if job.admitted {
                handle_attest(job.stream, st, rules);
            }
        }));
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
    serve_attest_on(listener, st, rules, admit, ATTEST_WORKERS).await
}

/// [`serve_attest`] with `workers` slots (tests shrink it).
async fn serve_attest_on(
    listener: UnixListener,
    st: Arc<EdgeState>,
    rules: PeerRules,
    admit: impl Fn(&UnixStream) -> bool,
    workers: usize,
) {
    let tx = match start_workers(workers, st, rules) {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %e, "mail attest: can't start workers; attestation is off");
            return;
        }
    };
    let slots = Arc::new(Semaphore::new(workers));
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
        let admitted = admit(&stream);
        if !admitted {
            tracing::warn!("mail attest socket: refused a connection from the wrong uid");
        }
        // Even a refused connection is closed on a worker: descriptors may sit unread in it.
        let job = match stream.into_std() {
            Ok(stream) => Job {
                stream,
                admitted,
                _slot: slot,
            },
            Err(e) => {
                tracing::error!(error = %e, "mail attest: can't hand a connection to a worker");
                continue;
            }
        };
        // The queue holds `workers` jobs and at most `workers` slots are out, so it is never full;
        // a send fails only if every worker is gone, and then the job is closed off the runtime too.
        if let Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) = tx.try_send(job) {
            tracing::error!("mail attest: no worker took a connection");
            std::thread::spawn(move || drop(job));
        }
    }
}

#[cfg(test)]
#[path = "attest_tests.rs"]
mod tests;

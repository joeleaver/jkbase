//! The server's side of submission attestation (`jkbase_common::mail_attest`): who is on the
//! socket the edge hands over, read from the socket itself ([`super::peer`]), and the tickets a
//! keyless gateway send must present at `authorize`.
//!
//! **Who is on the socket** is the allocation that holds the peer address now, and only if the
//! socket has heard from that allocation: it received data within [`PeerRules::fresh`]
//! ([`super::peer`]), and that data arrived more than [`HANDOVER_SLACK_MS`] after the allocation
//! took the address ([`heard_since`]). Without this, a socket the edge kept from a deleted VM
//! (still `ESTABLISHED`: nobody wrote to it) would be read as whichever project's VM took the
//! address next. Both ops ([`ATTEST_GATEWAY`] at accept, [`ATTEST_TICKET`] as a body ends) apply
//! the rule: admission names a project too.
//!
//! **Why "after the allocation" means "the holder's".** An address is freed (its row removed, so
//! `allocate_vm` can hand it out) only once its guest can't send: teardown reaps the VM's
//! Firecracker first, and boot's orphan reaping deletes its TAP first (`jkbase-server`'s
//! `orphan_allocs`; a TAP that won't go keeps the slot). From then on no frame from the old guest
//! reaches the bridge, and the ebtables source guard keeps every other guest off the address; the
//! new row is stamped later still. The slack covers the jiffy the kernel's arrival time is rounded
//! to and frames already inside the stack at the cut-off (microseconds); a new VM takes seconds to
//! boot, so honest data is never inside it.
//!
//! **One clock.** The stamp ([`crate::host_clock::HeldSince`]) and the arrival
//! ([`super::peer::Peer::heard_ms`]) are both `CLOCK_MONOTONIC` on this host, read with the
//! `TCP_INFO` itself: no wall-clock step, and nothing the edge delays (our close, the answer),
//! moves one against the other. A stamp of another boot or host is placed by
//! [`crate::host_clock::holder_since`]: an earlier boot here holds from 0, an unstamped row from
//! when this server started, another host's clock (an HA move written by the leader) not at all.
//!
//! **Not a 4-tuple book.** Remembering the allocation each connection was first attested under,
//! and refusing it under another, adds nothing: the edge chooses when to first ask, so a socket
//! kept from a deleted VM is "first seen" under its next holder, and the same arrival check is what
//! refuses it then.
//!
//! **Tickets** are 256 random bits, kept in memory only (a restart forgets them: the edge asks for
//! one per message), single-use, [`TICKET_TTL_SECS`] long, and bound to the attested address and
//! the allocation that held it ([`GatewayOwner`]: project and stamp). `authorize` takes its ticket
//! out of the book before anything else and resolves the address again in its own transaction;
//! any other holder than the ticket's, the same project allocated anew included, is refused. One
//! address holds at most [`MAX_TICKETS_PER_PEER`], so one live socket can't fill the book that
//! every project's gateway sends share.
//!
//! **Off the runtime, and never waiting on a close.** Reading a passed descriptor runs on
//! [`ATTEST_WORKERS`] dedicated threads, never a tokio worker, and every descriptor a connection
//! brought (the passed sockets, the Unix stream with whatever sits unread in it, the listener
//! itself) is closed by [`super::release`], which never waits on the edge's `SO_LINGER`. So a
//! hostile edge's lingering closes pin neither the runtime nor a worker: attestation answers
//! everyone else as before. The accept loop never registers a connection with the runtime (it
//! accepts on a `std` listener when the runtime says it is readable), so no error path drops one
//! there. We never change options on the passed socket (they are the edge's too). Detached
//! threads: a stuck worker never holds up the runtime's shutdown (a zero-bounce upgrade).
//!
//! What this closes: a compromised edge can no longer send as, spend the caps of, or pause the
//! streams of a project with no live connection on the listener, nor ask which project holds an
//! address. What it can't: the edge still sees the plaintext of connected sessions, can send
//! what it likes inside them, and holds the provider send credential.

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use argon2::password_hash::rand_core::{OsRng, RngCore};
use jkbase_common::mail_attest::{ATTEST_GATEWAY, ATTEST_TICKET, AttestResponse, TICKET_TTL_SECS};
use jkbase_common::vm_role::VmRole;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::edge::EdgeState;
use super::peer::{NotAPeer, Peer, PeerRules, recv_with_fds, verify_peer};
use super::release::{Released, release};
use crate::host_clock::{Here, holder_since};
use crate::store::{GatewayOwner, GatewayPeer};

/// Tickets outstanding at once: far above what the edge's 512 sessions ask for (one per message);
/// past it, expired ones go first, then the ask is `Unavailable`.
const MAX_TICKETS: usize = 4096;
/// Tickets one address may hold at once: a VM's sessions each hold one per message in flight.
const MAX_TICKETS_PER_PEER: usize = 32;
/// Each read and each write of one exchange: a stuck or slow edge can't hold a worker long.
const ATTEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Attestations in flight at once, each on its own dedicated thread.
const ATTEST_WORKERS: usize = 64;
/// How long after its allocation took the address a socket's data must have arrived: the kernel's
/// jiffy-rounded arrival time, and frames inside the stack when the old guest was cut off (module
/// docs). A VM takes seconds to boot after it's allocated.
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

/// Whether a socket that last heard from its address at `heard_ms` heard from the allocation
/// holding it since `since_ms` (both this boot's `CLOCK_MONOTONIC`, ms), not from the one before.
pub fn heard_since(since_ms: u64, heard_ms: u64) -> bool {
    heard_ms > since_ms.saturating_add(HANDOVER_SLACK_MS)
}

/// One attestation, on a worker thread: read the op and the socket the edge passed, answer for
/// its peer. Every descriptor received goes onto `passed`, for the caller to [`release`].
fn handle_attest(
    stream: &StdUnixStream,
    passed: &mut Vec<OwnedFd>,
    st: &EdgeState,
    rules: &PeerRules,
    here: &Here,
) {
    let timeouts = stream
        .set_nonblocking(false)
        .and_then(|()| stream.set_read_timeout(Some(ATTEST_TIMEOUT)))
        .and_then(|()| stream.set_write_timeout(Some(ATTEST_TIMEOUT)));
    if let Err(e) = timeouts {
        tracing::warn!(error = %e, "mail attest: socket setup failed");
        return;
    }
    let op = match recv_with_fds(stream.as_raw_fd(), passed) {
        Ok(Some(op)) => op,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(error = %e, "mail attest: unreadable request");
            return;
        }
    };
    let verdict = match (op, passed.as_slice()) {
        (ATTEST_GATEWAY | ATTEST_TICKET, [fd]) => verify_peer(fd.as_fd(), rules),
        _ => {
            tracing::warn!(op, fds = passed.len(), "mail attest: malformed request");
            return;
        }
    };
    let answer = match verdict {
        Err(why) => {
            // A client gone since accept is routine; anything else is an edge passing what it
            // shouldn't.
            tracing::warn!(?why, "mail attest: not a live submission connection");
            match why {
                NotAPeer::Idle(ip) if held_by_mail_vm(st, ip) => AttestResponse::Unavailable,
                _ => AttestResponse::Unknown,
            }
        }
        Ok(peer) => answer_for(st, peer, op == ATTEST_TICKET, here),
    };
    let body = serde_json::to_vec(&answer).expect("attest response serializes");
    let _ = (&*stream)
        .write_all(&body)
        .and_then(|()| stream.shutdown(std::net::Shutdown::Write));
}

/// Whether an address whose socket proves nothing is a mail VM's now. It is still told no name, but
/// to come back rather than `Unknown`: that is a `554`, on which a mail server returns its letters
/// to their writers, and a question that waited out a restart of this server is stale too. If the
/// holder can't be read it may be one.
fn held_by_mail_vm(st: &EdgeState, ip: Ipv4Addr) -> bool {
    let holder = st.store.mail_gateway_owner(IpAddr::V4(ip), &st.host_id);
    match holder {
        Ok(o) => o.is_some_and(|o| o.role == VmRole::Mail) && st.mailboxes,
        Err(e) => {
            tracing::error!(error = %e, "mail attest: gateway lookup failed");
            st.mailboxes
        }
    }
}

fn answer_for(st: &EdgeState, peer: Peer, ticket: bool, here: &Here) -> AttestResponse {
    let ip = IpAddr::V4(peer.ip);
    // Admission asks whether an app's project can send now; a message's ticket only who it is, so
    // the gate can say why it can't (paused: try later; not approved: don't).
    let found = match ticket {
        false => st.store.mail_gateway_sender(ip, &st.host_id),
        true => st.store.mail_gateway_owner(ip, &st.host_id),
    };
    let owner: GatewayOwner = match found {
        // While mailboxes are switched off a mail VM is nobody, at admission and for a ticket.
        Ok(Some(o)) if o.role == VmRole::Mail && !st.mailboxes => return AttestResponse::Unknown,
        Ok(Some(o)) => o,
        Ok(None) => return AttestResponse::Unknown,
        Err(e) => {
            tracing::error!(error = %e, "mail attest: gateway lookup failed");
            return AttestResponse::Unavailable;
        }
    };
    // As [`held_by_mail_vm`].
    let unproven = match owner.role {
        VmRole::Mail => AttestResponse::Unavailable,
        VmRole::App | VmRole::Db => AttestResponse::Unknown,
    };
    let Some(since) = holder_since(owner.held_since.as_ref(), here) else {
        tracing::warn!(
            %ip,
            "mail attest: the address's allocation was stamped on another host's clock"
        );
        return unproven;
    };
    if !heard_since(since, peer.heard_ms) {
        tracing::warn!(
            %ip,
            idle_ms = peer.idle_ms,
            "mail attest: the socket last heard from its address before the current holder took it"
        );
        return unproven;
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
        role: owner.role,
    }
}

/// One accepted connection for a worker. Its slot goes back once the worker is done with it
/// (its descriptors released, never waited on).
struct Job {
    stream: StdUnixStream,
    admitted: bool,
    _slot: OwnedSemaphorePermit,
}

/// Start `n` detached worker threads serving jobs from one queue.
fn start_workers(
    n: usize,
    st: Arc<EdgeState>,
    rules: PeerRules,
    here: Here,
) -> io::Result<SyncSender<Job>> {
    let (tx, rx) = sync_channel::<Job>(n);
    let rx = Arc::new(Mutex::new(rx));
    for i in 0..n {
        let (rx, st, here) = (rx.clone(), st.clone(), here.clone());
        std::thread::Builder::new()
            .name(format!("mail-attest-{i}"))
            .spawn(move || work(&rx, &st, &rules, &here))?;
    }
    Ok(tx)
}

fn work(rx: &Mutex<Receiver<Job>>, st: &EdgeState, rules: &PeerRules, here: &Here) {
    loop {
        let Job {
            stream,
            admitted,
            _slot,
        } = match rx.lock().unwrap_or_else(|e| e.into_inner()).recv() {
            Ok(job) => job,
            Err(_) => return,
        };
        let mut passed = Vec::new();
        // A panic loses one answer, never the worker, its slot, or a descriptor: `passed` holds
        // whatever was received.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if admitted {
                handle_attest(&stream, &mut passed, st, rules, here);
            }
        }));
        // Even a refused connection's stream may carry descriptors, unread.
        release((stream, passed));
    }
}

/// Accept forever on the attestation socket, serving connections `admit` lets in (jkbase-server
/// passes its `SO_PEERCRED` check of the edge uid, as for the edge socket).
pub async fn serve_attest(
    listener: StdUnixListener,
    st: Arc<EdgeState>,
    rules: PeerRules,
    admit: impl Fn(&StdUnixStream) -> bool,
) {
    serve_attest_on(listener, st, rules, admit, ATTEST_WORKERS).await
}

/// [`serve_attest`] with `workers` slots (tests shrink it).
async fn serve_attest_on(
    listener: StdUnixListener,
    st: Arc<EdgeState>,
    rules: PeerRules,
    admit: impl Fn(&StdUnixStream) -> bool,
    workers: usize,
) {
    // Dropped anywhere (an error here, the task aborted), the listener is released: its backlog
    // may hold connections with descriptors in flight.
    let listener = Released::new(listener);
    let Some(here) = Here::now(&st.host_id) else {
        tracing::error!("mail attest: this boot's id can't be read; attestation is off");
        return;
    };
    let listener = match listener
        .get_ref()
        .set_nonblocking(true)
        .and_then(|()| AsyncFd::with_interest(listener, Interest::READABLE))
    {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, "mail attest: can't watch the socket; attestation is off");
            return;
        }
    };
    let tx = match start_workers(workers, st, rules, here) {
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
        // A `std` stream from the start: never registered with the runtime, so nothing here
        // closes it on the runtime.
        let accepted = match listener.readable().await {
            Ok(mut ready) => match ready.try_io(|l| l.get_ref().get_ref().accept()) {
                Ok(r) => r,
                Err(_would_block) => continue,
            },
            Err(e) => Err(e),
        };
        let stream = match accepted {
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
        // Even a refused connection goes to a worker: descriptors may sit unread in it.
        let job = Job {
            stream,
            admitted,
            _slot: slot,
        };
        // The queue holds `workers` jobs and at most `workers` slots are out, so it is never full;
        // a send fails only if every worker is gone, and then the job is released here.
        if let Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) = tx.try_send(job) {
            tracing::error!("mail attest: no worker took a connection");
            release(job.stream);
        }
    }
}

#[cfg(test)]
#[path = "attest_tests.rs"]
mod tests;

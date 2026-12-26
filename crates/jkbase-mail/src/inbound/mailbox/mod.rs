//! Mail for managed mailboxes at the edge (docs/managed-mailboxes-design.md §5): what
//! [`super::InboundHandler`] does with a recipient the server calls a mailbox.
//!
//! - **RCPT** ([`rcpt`]): never in one transaction with an app's recipients, whose message stays byte
//!   for byte as it came (`452 4.5.3`, and the sender sends it twice). A sender the mail server would
//!   never take is refused here, and so is a message that is known not to fit now, for that mailbox
//!   alone: at DATA it could only be refused for all. If the sender doesn't say the size, a mailbox
//!   that might not have room for it gets a transaction of its own.
//! - **DATA** ([`data`]): authenticated as received, then [`headers::rewrite`]; room and a place in the
//!   daily cap reserved at the server; spooled ([`spool`]); `250`.
//! - **After** ([`dispatch`], [`slots`], [`offer`]): the copy goes when the server says delivered,
//!   deleted or purged, or has the loss of its message on record, and on nothing else.

mod body;
pub mod dispatch;
pub mod headers;
mod letter_ids;
mod offer;
pub mod slots;
pub mod spool;
mod store;
pub mod upload;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use jkbase_common::mail_inbound::{
    AcceptedRecipient, InboundReserveRequest, InboundReserveResponse, MailboxTarget, RcptDefer,
    sha256_hex, valid_envelope_from,
};
use tokio::sync::Semaphore;

use self::spool::{MailboxCopy, MailboxEnvelope, MailboxSpool, ceilings, cost_of};
use super::auth::{PREPEND_ROOM, Verdict, check_headers, unfold};
use super::spool::{InboundSpoolError, new_in_id};
use super::{InboundHandler, InboundRcpt, mixed, received};
use crate::inbound::policy::InboundPolicy;
use crate::smtp::{Envelope, Reply, SessionInfo};

/// What RCPT learned about an accepted mailbox.
#[derive(Debug, Clone)]
pub struct Taken {
    pub project_id: String,
    pub tenant: String,
    pub mailbox: MailboxTarget,
    pub max_size: u64,
    pub room: u64,
    pub queued_bytes_max: u64,
    pub mailbox_queued_bytes_max: u64,
}

/// A reservation whose answer was lost is given back at once, and again after these: the server may
/// have been at it still when the first release came. Until the server forgets it, days later, it
/// would take up the mailbox's room.
const RELEASE_AGAIN: [Duration; 4] = [
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(1800),
    Duration::from_secs(7200),
];
/// Reservations waiting for that at once; past it, the server's own clean-up has to do.
const RELEASES_MAX: usize = 1024;

pub(super) struct Mailboxes {
    pub spool: Arc<MailboxSpool>,
    releases: Arc<Semaphore>,
}

impl Mailboxes {
    pub fn new(spool: Arc<MailboxSpool>) -> Self {
        Self {
            spool,
            releases: Arc::new(Semaphore::new(RELEASES_MAX)),
        }
    }

    async fn release(
        &self,
        policy: &Arc<dyn InboundPolicy>,
        in_id: &str,
        of: Vec<MailboxTarget>,
        unanswered: bool,
    ) {
        let first = policy.release(in_id, &of).await;
        if let Err(e) = &first {
            tracing::warn!(error = %e, %in_id, "inbound: release failed");
        } else if !unanswered {
            return;
        }
        let Ok(permit) = self.releases.clone().try_acquire_owned() else {
            tracing::warn!(%in_id, "inbound: too many reservations to give back; left to expire");
            return;
        };
        let (policy, in_id) = (policy.clone(), in_id.to_string());
        tokio::spawn(async move {
            let _permit = permit;
            for wait in RELEASE_AGAIN {
                tokio::time::sleep(wait).await;
                if policy.release(&in_id, &of).await.is_ok() {
                    return;
                }
            }
            tracing::warn!(%in_id, "inbound: a reservation wasn't given back; left to expire");
        });
    }
}

pub(super) fn full() -> Reply {
    Reply::new(452, "4.2.2", "mailbox full; try later")
}

pub(super) fn unavailable() -> Reply {
    Reply::new(451, "4.3.0", "temporary failure; try again")
}

fn too_big() -> Reply {
    Reply::new(552, "5.3.4", "message too big")
}

/// The server's answer to RCPT was a mailbox that takes mail.
pub(super) fn rcpt(
    h: &InboundHandler,
    env: &Envelope<InboundRcpt>,
    t: Taken,
) -> Result<InboundRcpt, Reply> {
    if !h.mailboxes.as_ref().is_some_and(|m| m.spool.takes_mail()) {
        return Err(unavailable());
    }
    if let Some(r) = headers::refused_sender(&env.from) {
        return Err(r);
    }
    if h.budget.host_full() {
        return Err(Reply::new(452, "4.3.1", "insufficient system storage"));
    }
    // With what we add; nothing if the client didn't say.
    let size = match env.size {
        0 => 0,
        n => n.saturating_add(PREPEND_ROOM as u64),
    };
    let cost = cost_of(size, 1);
    let ceilings = ceilings(&t);
    if size > t.max_size || env.size > 0 && ceilings.iter().any(|(_, max)| cost > *max) {
        return Err(too_big());
    }
    let over = |(k, max): &(String, u64)| h.budget.project(k).saturating_add(cost) > *max;
    if t.room == 0 || size > t.room || ceilings.iter().any(over) {
        return Err(full());
    }
    let mut others = env.recipients.iter().filter_map(|(_, r)| match r {
        InboundRcpt::Mailbox(o) if o.mailbox != t.mailbox => Some(o),
        _ => None,
    });
    let alone = tight(h, &t);
    if env.size == 0 && others.any(|o| alone || tight(h, o)) {
        return Err(mixed());
    }
    Ok(InboundRcpt::Mailbox(t))
}

/// Whether a message it takes might not fit now.
fn tight(h: &InboundHandler, t: &Taken) -> bool {
    let cost = cost_of(t.max_size, 1);
    let over = |(k, max): &(String, u64)| h.budget.project(k).saturating_add(cost) > *max;
    t.room < t.max_size || ceilings(t).iter().any(over)
}

fn deferred(reason: RcptDefer) -> Reply {
    match reason {
        RcptDefer::DailyCap => Reply::new(452, "4.2.2", "recipient over quota; try later"),
        RcptDefer::Unavailable => Reply::new(452, "4.3.0", "recipient unavailable; try later"),
        RcptDefer::MailboxFull => full(),
        RcptDefer::MailboxUnavailable => unavailable(),
    }
}

/// One copy for each mailbox, with the addresses it was sent to.
fn copies(recipients: &[(String, Taken)], now: u64) -> Vec<MailboxCopy> {
    let mut out: Vec<MailboxCopy> = Vec::new();
    for (to, t) in recipients {
        match out.iter_mut().find(|c| c.mailbox == t.mailbox) {
            Some(c) => c.recipients.push(to.clone()),
            None => out.push(MailboxCopy {
                project_id: t.project_id.clone(),
                tenant: t.tenant.clone(),
                mailbox: t.mailbox.clone(),
                recipients: vec![to.clone()],
                attempts: 0,
                next_attempt_unix: now,
                set_aside: false,
            }),
        }
    }
    out
}

/// As the server wants them: each address with its mailbox.
fn accepted_recipients(copies: &[MailboxCopy]) -> Vec<AcceptedRecipient> {
    copies
        .iter()
        .flat_map(|c| {
            c.recipients.iter().map(|r| AcceptedRecipient {
                project_id: c.project_id.clone(),
                recipient: r.clone(),
                mailbox: Some(c.mailbox.clone()),
            })
        })
        .collect()
}

/// End of DATA of a transaction for mailboxes alone.
pub(super) async fn data(
    h: &InboundHandler,
    info: &SessionInfo,
    from: String,
    recipients: Vec<(String, Taken)>,
    message: Vec<u8>,
) -> Reply {
    let Some(m) = h.mailboxes.as_ref().filter(|m| m.spool.takes_mail()) else {
        return unavailable();
    };
    if let Err(why) = check_headers(&message) {
        return Reply::new(552, "5.3.4", why);
    }
    if !headers::well_formed(&message) {
        return Reply::new(550, "5.6.0", "malformed header");
    }
    if !valid_envelope_from(&from) {
        return Reply::new(553, "5.1.7", "bad sender address");
    }
    if let Some(r) = headers::refused_sender(&from) {
        return r;
    }
    // As received: a signature may cover a field that goes.
    let outcome = h.auth.check(info.peer, &info.helo, &from, &message).await;
    match outcome.verdict {
        Verdict::Accept => {}
        Verdict::Reject(why) => return Reply::new(550, "5.7.1", why),
        Verdict::Defer(why) => return Reply::new(451, "4.7.0", why),
    }
    let in_id = new_in_id();
    let now = chrono::Utc::now();
    let head = format!(
        "{}Authentication-Results: {}\r\nX-Jkbase-Auth: {}\r\n",
        received(info, &h.hostname, &in_id, now),
        outcome.results,
        outcome.word.as_str(),
    );
    // The session reserved twice the message for this.
    let full_message = headers::rewrite(&message, &head);
    drop(message);

    let size = full_message.len() as u64;
    let mut limits: BTreeMap<String, u64> = BTreeMap::new();
    for (key, max) in recipients.iter().flat_map(|(_, t)| ceilings(t)) {
        limits
            .entry(key)
            .and_modify(|m| *m = max.min(*m))
            .or_insert(max);
    }
    if recipients.iter().any(|(_, t)| size > t.max_size)
        || limits.values().any(|max| cost_of(size, 1) > *max)
    {
        return too_big();
    }
    if recipients.iter().any(|(_, t)| size > t.room) {
        return full();
    }
    let received_unix = now.timestamp().max(0) as u64;
    let copies = copies(&recipients, received_unix);
    let of: Vec<MailboxTarget> = copies.iter().map(|c| c.mailbox.clone()).collect();
    let request = InboundReserveRequest {
        in_id: in_id.clone(),
        recipients: accepted_recipients(&copies),
        size: Some(size),
    };
    match h.policy.reserve(&request).await {
        Ok(InboundReserveResponse::Reserved) => {}
        Ok(InboundReserveResponse::Defer { reason }) => return deferred(reason),
        Err(e) => {
            tracing::warn!(error = %e, "inbound: reserve failed");
            m.release(&h.policy, &in_id, of, true).await;
            return unavailable();
        }
    }
    let envelope = MailboxEnvelope {
        in_id: in_id.clone(),
        envelope_from: from,
        remote_ip: info.peer.to_string(),
        received_unix,
        auth_results: unfold(&outcome.results),
        size,
        sha256: sha256_hex(&full_message),
        cost: 0,
        reported: false,
        body_missing_since: None,
        body_damage: None,
        copies,
    };
    let Err(e) = m.spool.accept(envelope, &limits, full_message).await else {
        tracing::info!(%in_id, peer = %info.peer, size, mailboxes = of.len(), "inbound: accepted");
        return Reply::new(250, "2.0.0", format!("queued as {in_id}"));
    };
    m.release(&h.policy, &in_id, of, false).await;
    match e {
        InboundSpoolError::HostFull => Reply::new(452, "4.3.1", "insufficient system storage"),
        InboundSpoolError::ProjectFull(_) => full(),
        InboundSpoolError::Io(e) => {
            tracing::error!(error = %e, "inbound: mailbox spool write failed");
            unavailable()
        }
    }
}

#[cfg(test)]
mod script;
#[cfg(test)]
mod tests;

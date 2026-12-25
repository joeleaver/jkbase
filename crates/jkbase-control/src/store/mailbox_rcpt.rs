//! Managed mailboxes: who gets a message, decided at `RCPT` from the host's own tables with the VM
//! asleep (docs/managed-mailboxes-design.md §5.2).
//!
//! As for app mail ([`super::mail_inbound_gate`]) it is decided at `RCPT`, again when the message is
//! there and its room is reserved, and then recorded. But a mailbox's message that got its `250` is
//! recorded whatever has changed since. Asked only while mailboxes are switched on
//! ([`crate::mail::inbound::InboundEdge::mailboxes`]).

use super::mail_domains::{decode, unreadable_row};
use super::mail_inbound::{MAX_INBOUND_RECIPIENTS, valid_in_id};
use super::mail_inbound_gate::{GateTables, count_in};
use super::mailbox_held::{copy_in, mailbox_daily_key, put_copy, valid_target, waiting_key};
use super::mailbox_plane::under;
use super::*;
use crate::mail::policy::day_of;
use jkbase_common::mail_inbound::{
    AcceptedRecipient, AcceptedReport, InboundReserveResponse, MAX_INBOUND_MESSAGE_BYTES,
    MailboxTarget, RcptDefer, RcptReject, RcptResponse, valid_envelope_from,
};
use std::collections::BTreeMap;
use std::net::IpAddr;

/// Messages one mailbox takes a day (UTC): a cap of its own, apart from the app's
/// `mail_received_per_day`.
pub const MAILBOX_RECEIVED_PER_DAY: u64 = 5_000;
/// One mailbox may fill this part of its project's spool ceiling: one over it.
const MAILBOX_SPOOL_SHARE: u64 = 4;

/// The answer for one recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailboxRcpt {
    /// `250`, if the message is no larger than `room`.
    Take {
        project_id: String,
        tenant_id: String,
        mbx_id: String,
        mailbox_id: String,
        /// The mailbox's main address, whichever of its addresses was asked for.
        address: String,
        room: u64,
    },
    /// The project's mail, but no mailbox's: its `[mail.inbound]` rule is asked next. Never said
    /// of the platform's own domain.
    NotAMailbox,
    /// `550`
    Reject(RcptReject),
    /// `451`: the sender tries again.
    TryLater,
    /// `452`: no room.
    Full,
}

fn defer(reason: RcptDefer) -> InboundReserveResponse {
    InboundReserveResponse::Defer { reason }
}

/// The addresses of each mailbox in a request: one copy each. `None` if it isn't all mailboxes'.
fn by_mailbox(
    to: &[AcceptedRecipient],
) -> Option<BTreeMap<&MailboxTarget, Vec<&AcceptedRecipient>>> {
    if to.is_empty() || to.len() > MAX_INBOUND_RECIPIENTS {
        return None;
    }
    let mut out: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for a in to {
        let t = a.mailbox.as_ref().filter(|t| valid_target(t))?;
        out.entry(t).or_default().push(a);
    }
    Some(out)
}

fn addresses(to: &[&AcceptedRecipient]) -> Vec<String> {
    to.iter().map(|a| a.recipient.clone()).collect()
}

/// Add `n`, which may be negative, to a mailbox's count of `day`.
fn count(txn: &redb::WriteTransaction, t: &MailboxTarget, day: u64, n: i64) -> Result<()> {
    let mut daily = txn.open_table(MAIL_INBOUND_DAILY)?;
    let key = mailbox_daily_key(t, day);
    let new = count_in(&daily, &key)?.saturating_add_signed(n);
    daily.insert(key.as_str(), serde_json::to_vec(&new)?.as_slice())?;
    Ok(())
}

/// A mailbox that takes mail, room aside.
struct Taker {
    project_id: String,
    tenant_id: String,
    target: MailboxTarget,
    mailbox: Mailbox,
}

impl Store {
    /// A mailbox wins over the app's rule in any state, so a deleted one's mail never reaches the
    /// app. Whatever can't be told is [`MailboxRcpt::TryLater`], never a rejection.
    pub fn mailbox_rcpt(&self, recipient: &str) -> Result<MailboxRcpt> {
        Self::mailbox_rcpt_in(&self.db.begin_read()?, recipient)
    }

    fn mailbox_rcpt_in(txn: &impl ReadTxn, recipient: &str) -> Result<MailboxRcpt> {
        let who = match Self::mailbox_of_in(txn, recipient)? {
            Ok(who) => who,
            Err(answer) => return Ok(answer),
        };
        Ok(match Self::room_in(txn, &who)? {
            None => MailboxRcpt::TryLater,
            Some(0) => MailboxRcpt::Full,
            Some(room) => MailboxRcpt::Take {
                project_id: who.project_id,
                tenant_id: who.tenant_id,
                mbx_id: who.target.mbx_id,
                mailbox_id: who.target.mailbox_id,
                address: who.mailbox.address,
                room,
            },
        })
    }

    /// What the mailbox can still take, by the VM's last report and the copies it has yet to get.
    /// `None`: those can't be read. Goes through all of them, so once a mailbox, not once an address.
    fn room_in(txn: &impl ReadTxn, who: &Taker) -> Result<Option<u64>> {
        let (t, m) = (&who.target, &who.mailbox);
        let undelivered = match Self::undelivered_in(txn, t) {
            Ok(n) => n,
            Err(e) => {
                tracing::error!(mbx = %t.mbx_id, mailbox = %t.mailbox_id, error = %e,
                    "a mailbox's undelivered mail can't be read; it takes no more");
                return Ok(None);
            }
        };
        let left = m.quota_bytes.saturating_sub(m.used_bytes);
        let left = left.saturating_sub(m.queued_bytes);
        Ok(Some(left.saturating_sub(undelivered)))
    }

    /// The mailbox that takes the recipient's mail if it has room; `Err`: the answer without one.
    fn mailbox_of_in(
        txn: &impl ReadTxn,
        recipient: &str,
    ) -> Result<std::result::Result<Taker, MailboxRcpt>> {
        let Some((local, _)) = split_recipient(recipient) else {
            return Ok(Err(MailboxRcpt::Reject(RcptReject::BadAddress)));
        };
        // Closed again before the plane is read: a write transaction opens a table once.
        let (md, nobody) = {
            // The domain's owner, approved and still bound: the same reading as the app's rule.
            let gate = GateTables::open(|d| txn.read_table(d))?;
            let Some((_, md)) = gate.bound(recipient)? else {
                return Ok(Err(MailboxRcpt::Reject(RcptReject::UnknownDomain)));
            };
            // Nobody's address on the platform's own domain is ever the app's to answer for.
            let nobody = if gate.apps(&md)? {
                MailboxRcpt::NotAMailbox
            } else {
                MailboxRcpt::Reject(RcptReject::UnknownRecipient)
            };
            (md, nobody)
        };
        let Some(plane) = Self::plane_bound_in(txn, &md.project_id)? else {
            return Ok(Err(nobody));
        };
        let base = local.split_once('+').map_or(local.as_str(), |(b, _)| b);
        let wanted = format!("{base}@{}", md.domain);
        let (found, unreadable) = Self::find_mailbox_in(txn, &plane.mbx_id, |m| m.has(&wanted))?;
        let Some(m) = found else {
            // The row that can't be read may be the one.
            return Ok(Err(if unreadable {
                MailboxRcpt::TryLater
            } else {
                nobody
            }));
        };
        match m.state {
            MailboxState::Active | MailboxState::Suspended => {}
            MailboxState::Deleted => {
                return Ok(Err(MailboxRcpt::Reject(RcptReject::UnknownRecipient)));
            }
            MailboxState::Unknown => return Ok(Err(MailboxRcpt::TryLater)),
        }
        let up = match plane.state {
            // Down for a while is fine: the spool holds what is accepted meanwhile.
            PlaneState::On | PlaneState::Starting | PlaneState::Upgrading => !plane.shut,
            PlaneState::Off | PlaneState::Revoked | PlaneState::Failed | PlaneState::Unknown => {
                false
            }
        };
        if !up || m.refused || m.vm_account_id.is_none() {
            return Ok(Err(MailboxRcpt::TryLater));
        }
        let target = MailboxTarget {
            mbx_id: plane.mbx_id,
            mailbox_id: m.id.clone(),
        };
        Ok(Ok(Taker {
            project_id: md.project_id,
            tenant_id: md.tenant_id,
            target,
            mailbox: m,
        }))
    }

    /// The plane's mailbox that `is` it, and whether a row couldn't be read, which may be the one.
    pub(super) fn find_mailbox_in(
        txn: &impl ReadTxn,
        mbx_id: &str,
        is: impl Fn(&Mailbox) -> bool,
    ) -> Result<(Option<Mailbox>, bool)> {
        let (lo, hi) = under(mbx_id);
        let (mut found, mut unreadable) = (None, false);
        for e in txn.read_table(MAILBOXES)?.range(lo.as_str()..hi.as_str())? {
            let (k, v) = e?;
            match decode::<Mailbox>(v.value()) {
                Ok(m) if is(&m) => found = Some(m),
                Ok(_) => {}
                Err(e) => {
                    unreadable_row("mailbox", k.value(), &e);
                    unreadable = true;
                }
            }
        }
        Ok((found, unreadable))
    }

    /// What the edge hears at `RCPT`; `None`: no mailbox's, so the app's rule is asked.
    pub fn mailbox_inbound_rcpt(&self, recipient: &str, now: u64) -> Result<Option<RcptResponse>> {
        let defer = |reason| Ok(Some(RcptResponse::Defer { reason }));
        let txn = self.db.begin_read()?;
        let (project_id, tenant, mailbox, address, room) =
            match Self::mailbox_rcpt_in(&txn, recipient)? {
                MailboxRcpt::Take {
                    project_id,
                    tenant_id,
                    mbx_id,
                    mailbox_id,
                    address,
                    room,
                } => {
                    let t = MailboxTarget { mbx_id, mailbox_id };
                    (project_id, tenant_id, t, address, room)
                }
                MailboxRcpt::NotAMailbox => return Ok(None),
                MailboxRcpt::Reject(reason) => return Ok(Some(RcptResponse::Reject { reason })),
                MailboxRcpt::TryLater => return defer(RcptDefer::MailboxUnavailable),
                MailboxRcpt::Full => return defer(RcptDefer::MailboxFull),
            };
        let daily = txn.open_table(MAIL_INBOUND_DAILY)?;
        if count_in(&daily, &mailbox_daily_key(&mailbox, day_of(now)))? >= MAILBOX_RECEIVED_PER_DAY
        {
            return defer(RcptDefer::DailyCap);
        }
        let quota: QuotaLimits = match txn.open_table(QUOTAS)?.get(project_id.as_str())? {
            Some(v) => decode(v.value())?,
            None => DEFAULT_QUOTA,
        };
        Ok(Some(RcptResponse::Mailbox {
            project_id,
            tenant,
            mailbox,
            address,
            max_size: MAX_INBOUND_MESSAGE_BYTES,
            room,
            queued_bytes_max: quota.mail_queued_bytes_max,
            mailbox_queued_bytes_max: quota.mail_queued_bytes_max / MAILBOX_SPOOL_SHARE,
        }))
    }

    /// Before the `250`: decide each recipient again and hold room for `size` and a place in the
    /// daily cap in every mailbox, or in none. The store has one writer, so messages that arrive
    /// together can't fill a mailbox beyond its room. `None`: malformed.
    pub fn reserve_mailbox_inbound(
        &self,
        in_id: &str,
        recipients: &[AcceptedRecipient],
        size: Option<u64>,
        now: u64,
    ) -> Result<Option<InboundReserveResponse>> {
        let size = size.filter(|s| (1..=MAX_INBOUND_MESSAGE_BYTES).contains(s));
        let (Some(size), Some(wanted), true) = (size, by_mailbox(recipients), valid_in_id(in_id))
        else {
            return Ok(None);
        };
        let day = day_of(now);
        let txn = self.db.begin_write()?;
        for (t, to) in wanted {
            if copy_in(&txn.open_table(MAIL_INBOUND)?, t, in_id)?.is_some() {
                continue; // a retried reserve
            }
            let mut who = None;
            for a in &to {
                match Self::mailbox_of_in(&*txn, &a.recipient)? {
                    Ok(w) if w.project_id == a.project_id && w.target == *t => who = Some(w),
                    // Another's by now, or nobody's: the sender retries and `RCPT` says which.
                    _ => return Ok(Some(defer(RcptDefer::MailboxUnavailable))),
                }
            }
            let Some(who) = who else {
                return Ok(None);
            };
            match Self::room_in(&*txn, &who)? {
                None => return Ok(Some(defer(RcptDefer::MailboxUnavailable))),
                Some(room) if size > room => return Ok(Some(defer(RcptDefer::MailboxFull))),
                Some(_) => {}
            }
            let taken = count_in(
                &txn.open_table(MAIL_INBOUND_DAILY)?,
                &mailbox_daily_key(t, day),
            )?;
            if taken >= MAILBOX_RECEIVED_PER_DAY {
                return Ok(Some(defer(RcptDefer::DailyCap)));
            }
            count(&txn, t, day, 1)?;
            let copy = MailboxCopy {
                in_id: in_id.into(),
                mailbox_id: t.mailbox_id.clone(),
                recipients: addresses(&to),
                envelope_from: String::new(),
                remote_ip: String::new(),
                size,
                created_unix: now,
                past_since: None,
                count: None,
                state: MailboxCopyState::Reserved { day },
            };
            let mut rows = txn.open_table(MAIL_INBOUND)?;
            put_copy(&mut rows, &waiting_key(t, in_id), &copy)?;
        }
        txn.commit()?;
        Ok(Some(InboundReserveResponse::Reserved))
    }

    /// Give back what a message that was never spooled had reserved. Idempotent; one that was
    /// accepted stays.
    pub fn release_mailbox_inbound(&self, in_id: &str, from: &[MailboxTarget]) -> Result<usize> {
        if !valid_in_id(in_id) || from.len() > MAX_INBOUND_RECIPIENTS {
            return Ok(0);
        }
        let mut released = 0;
        let txn = self.db.begin_write()?;
        for t in from.iter().filter(|t| valid_target(t)) {
            let day = {
                let mut rows = txn.open_table(MAIL_INBOUND)?;
                let Some(MailboxCopyState::Reserved { day }) =
                    copy_in(&rows, t, in_id)?.map(|c| c.state)
                else {
                    continue;
                };
                rows.remove(waiting_key(t, in_id).as_str())?;
                day
            };
            count(&txn, t, day, -1)?;
            released += 1;
        }
        txn.commit()?;
        Ok(released)
    }

    /// Record a spooled message, metered and counted, once per mailbox however often it is
    /// reported. It has had its `250`, so nothing about the mailbox, its address or its project
    /// refuses it now, nor does a reservation that is gone. One purged since needs no record; one
    /// that is unknown gets none, and at delivery the edge is told to keep the copy. `false`:
    /// malformed, nothing written.
    pub fn record_mailbox_inbound_accepted(&self, r: &AcceptedReport, now: u64) -> Result<bool> {
        let (Ok(remote_ip), Some(wanted)) =
            (r.remote_ip.parse::<IpAddr>(), by_mailbox(&r.recipients))
        else {
            return Ok(false);
        };
        if !valid_in_id(&r.in_id)
            || r.size > MAX_INBOUND_MESSAGE_BYTES
            || !valid_envelope_from(&r.envelope_from)
        {
            return Ok(false);
        }
        let txn = self.db.begin_write()?;
        for (t, to) in wanted {
            let had = copy_in(&txn.open_table(MAIL_INBOUND)?, t, &r.in_id)?;
            let reserved = match had.map(|c| c.state) {
                Some(MailboxCopyState::Reserved { .. }) => true,
                Some(_) => continue, // reported before
                None => false,
            };
            if !reserved {
                let (m, unreadable) =
                    Self::find_mailbox_in(&*txn, &t.mbx_id, |m| m.id == t.mailbox_id)?;
                if m.is_none() {
                    // It may be the one: the edge reports again.
                    anyhow::ensure!(!unreadable, "a mailbox of {} can't be read", t.mbx_id);
                    if !Self::mailbox_purged_in(&*txn, &t.mbx_id, &t.mailbox_id)? {
                        tracing::error!(in_id = %r.in_id, mbx = %t.mbx_id, mailbox = %t.mailbox_id,
                            "mail was accepted for a mailbox that isn't known");
                    }
                    continue;
                }
                count(&txn, t, day_of(now), 1)?;
            }
            let copy = MailboxCopy {
                in_id: r.in_id.clone(),
                mailbox_id: t.mailbox_id.clone(),
                recipients: addresses(&to),
                envelope_from: r.envelope_from.clone(),
                remote_ip: remote_ip.to_string(),
                size: r.size,
                created_unix: now,
                past_since: None,
                count: None,
                state: MailboxCopyState::Waiting { held: None },
            };
            {
                let mut rows = txn.open_table(MAIL_INBOUND)?;
                put_copy(&mut rows, &waiting_key(t, &r.in_id), &copy)?;
            }
            // The project these mailboxes are of, not whoever has its name by now.
            if let Some(plane) = Self::plane_by_id_in(&*txn, &t.mbx_id)? {
                let hour = now - now % 3600;
                Self::add_mail_received_usage_in(&txn, &plane.project_id, hour, 1, r.size)?;
            }
        }
        txn.commit()?;
        Ok(true)
    }
}

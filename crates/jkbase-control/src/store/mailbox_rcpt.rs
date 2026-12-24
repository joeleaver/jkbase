//! Managed mailboxes: who gets a message, decided at `RCPT` from the host's own tables with the VM
//! asleep (docs/managed-mailboxes-design.md §5.2).
//!
//! **Not asked by anything yet.** The live gate ([`super::mail_inbound_gate`]) answers without it
//! until deliveries work: a `250` for a mailbox before that would lose the message.

use super::mail_domains::{decode, unreadable_row};
use super::mail_inbound_gate::GateTables;
use super::mailbox_plane::under;
use super::*;
use jkbase_common::mail_inbound::RcptReject;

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

/// Bytes the host has accepted for `(mbx_id, mailbox id)` and not yet delivered.
pub type Undelivered<'a> = &'a dyn Fn(&str, &str) -> u64;

impl Store {
    /// A mailbox wins over the app's rule in any state, so a deleted one's mail never reaches the
    /// app. Whatever can't be told is [`MailboxRcpt::TryLater`], never a rejection.
    pub fn mailbox_rcpt(&self, recipient: &str, undelivered: Undelivered) -> Result<MailboxRcpt> {
        let Some((local, _)) = split_recipient(recipient) else {
            return Ok(MailboxRcpt::Reject(RcptReject::BadAddress));
        };
        let txn = self.db.begin_read()?;
        // The domain's owner, approved and still bound: the same reading as the app's rule.
        let gate = GateTables::open(|d| txn.open_table(d))?;
        let Some((_, md)) = gate.bound(recipient)? else {
            return Ok(MailboxRcpt::Reject(RcptReject::UnknownDomain));
        };
        // Nobody's address on the platform's own domain is ever the app's to answer for.
        let nobody = if gate.apps(&md)? {
            MailboxRcpt::NotAMailbox
        } else {
            MailboxRcpt::Reject(RcptReject::UnknownRecipient)
        };
        let Some(plane) = Self::plane_bound_in(&txn, &md.project_id)? else {
            return Ok(nobody);
        };
        let base = local.split_once('+').map_or(local.as_str(), |(b, _)| b);
        let wanted = format!("{base}@{}", md.domain);
        let (lo, hi) = under(&plane.mbx_id);
        let mut unreadable = false;
        let mut found = None;
        for e in txn.open_table(MAILBOXES)?.range(lo.as_str()..hi.as_str())? {
            let (k, v) = e?;
            match decode::<Mailbox>(v.value()) {
                Ok(m) if m.has(&wanted) => found = Some(m),
                Ok(_) => {}
                Err(e) => {
                    unreadable_row("mailbox", k.value(), &e);
                    unreadable = true;
                }
            }
        }
        let Some(m) = found else {
            // The row that can't be read may be the one.
            return Ok(if unreadable {
                MailboxRcpt::TryLater
            } else {
                nobody
            });
        };
        match m.state {
            MailboxState::Active | MailboxState::Suspended => {}
            MailboxState::Deleted => {
                return Ok(MailboxRcpt::Reject(RcptReject::UnknownRecipient));
            }
            MailboxState::Unknown => return Ok(MailboxRcpt::TryLater),
        }
        let up = match plane.state {
            // Down for a while is fine: the spool holds what is accepted meanwhile.
            PlaneState::On | PlaneState::Starting | PlaneState::Upgrading => !plane.shut,
            PlaneState::Off | PlaneState::Revoked | PlaneState::Failed | PlaneState::Unknown => {
                false
            }
        };
        if !up || m.refused || m.vm_account_id.is_none() {
            return Ok(MailboxRcpt::TryLater);
        }
        let room = m
            .quota_bytes
            .saturating_sub(m.used_bytes)
            .saturating_sub(m.queued_bytes)
            .saturating_sub(undelivered(&plane.mbx_id, &m.id));
        if room == 0 {
            return Ok(MailboxRcpt::Full);
        }
        Ok(MailboxRcpt::Take {
            project_id: md.project_id,
            tenant_id: md.tenant_id,
            mbx_id: plane.mbx_id,
            mailbox_id: m.id,
            address: m.address,
            room,
        })
    }
}

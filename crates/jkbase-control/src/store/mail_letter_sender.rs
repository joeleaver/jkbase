//! Whether a letter from an address may go now: **one rule, asked twice**, by the gate before the
//! mail server gets its `250` (`mail_personal.rs`) and by the edge before the letter goes to the
//! provider (`mail_ledger.rs`). Were they two rules, a letter the gate takes and the other doesn't
//! would be accepted and then thrown away (docs/managed-mailboxes-design.md §6.1).
//!
//! What the answer means differs only by when it is asked:
//!
//! | | at the gate | after the `250` |
//! |---|---|---|
//! | [`Stop::Wait`]: it passes by itself, or by an operator's hand | `451`: the mail server keeps it | held, until the edge's horizon fails it |
//! | [`Stop::Never`] | `550`: the mail server tells the writer | failed, with the reason in the send log |
//!
//! What only one of them asks is there on purpose: the gate, that mailboxes are on and that the
//! caps have room (accepted is accepted, and counted then); the edge, that the address is still
//! the same mailbox's and the
//! project's outbound mail the approval it was accepted under (`mail_id`). A recipient refused in
//! between refuses the letter at the gate, and after it is taken off, so that the rest go.

use super::mail_domains::{Binding, binding_in, unreadable_row};
use super::mail_sends::decode;
use super::mailbox_plane::under;
use super::*;
use crate::mail::policy;
use jkbase_common::mail_edge::{AuthorizeResponse, CheckResponse, Refusal, RefusalCode, Stream};

/// Why a letter can't go now. The words are for its writer and for logs, so they name no address.
pub(super) enum Stop {
    Wait(Refusal),
    Never(Refusal),
}

impl Stop {
    fn wait(message: &str) -> Self {
        Stop::Wait(Refusal {
            code: RefusalCode::StreamUnavailable,
            message: message.into(),
        })
    }

    fn never(code: RefusalCode, message: &str) -> Self {
        Stop::Never(Refusal {
            code,
            message: message.into(),
        })
    }

    fn not_approved() -> Self {
        Stop::never(
            RefusalCode::NotApproved,
            "outbound mail is not approved for this project",
        )
    }

    pub(super) fn at_gate(self) -> AuthorizeResponse {
        match self {
            Stop::Wait(r) | Stop::Never(r) => AuthorizeResponse::Refused(r),
        }
    }

    pub(super) fn after_accept(self) -> CheckResponse {
        match self {
            Stop::Wait(r) => CheckResponse::Hold { reason: r.message },
            Stop::Never(r) => CheckResponse::Drop { reason: r.message },
        }
    }
}

/// Who writes a letter that may go.
pub(super) struct LetterSender {
    pub outbound: MailOutbound,
    /// The mailbox's id.
    pub mailbox: String,
}

impl Store {
    /// Whether `project_id`, while it is `tenant_id`'s, may send a letter from `from` (canonical).
    /// `Err` is a row that can't be read: ask again.
    ///
    /// The domain is `from`'s own, never one above it: a verified parent says nothing of a
    /// subdomain that was removed, or that the provider doesn't have yet.
    pub(super) fn letter_sender_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        tenant_id: &str,
        from: &str,
        mail_suffix: &str,
    ) -> Result<std::result::Result<LetterSender, Stop>> {
        const STREAM: Stream = Stream::Personal;
        let outbound = match Self::letters_approved_in(txn, project_id, tenant_id)? {
            Ok(o) => o,
            Err(stop) => return Ok(Err(stop)),
        };
        if let Some(paused) = Self::paused_in(txn, &outbound, STREAM)? {
            return Ok(Err(Stop::Wait(paused)));
        }
        let denied = || {
            Ok(Err(Stop::never(
                RefusalCode::FromNotAllowed,
                "the sender's address is not that of a mailbox that can send",
            )))
        };
        let newer = || {
            Ok(Err(Stop::wait(
                "this address can't be used at the moment; try again later",
            )))
        };
        let Some((_, domain)) = from.rsplit_once('@') else {
            return denied();
        };
        if policy::domain_within(domain, mail_suffix) {
            return denied();
        }
        let md: Option<MailDomain> = match txn.open_table(MAIL_DOMAINS)?.get(domain)? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        let Some(md) = md.filter(|md| md.project_id == project_id) else {
            return denied();
        };
        let bound = binding_in(&txn.open_table(DOMAINS)?, &txn.open_table(PROJECTS)?, &md)?;
        // What a newer build wrote is no verdict in this one, here as for the domain's keys.
        match (md.status, bound) {
            (_, Binding::Unbound) | (MailDomainStatus::Pending, _) => return denied(),
            (MailDomainStatus::Unknown, _) | (_, Binding::Indeterminate) => return newer(),
            (MailDomainStatus::Verified, Binding::Bound | Binding::Platform) => {}
        }
        let mailbox = match Self::mailbox_with_in(txn, project_id, from)? {
            Some(m) => match m.state {
                MailboxState::Active => m.id,
                // It can't sign in, so it can't write.
                MailboxState::Suspended | MailboxState::Deleted => return denied(),
                MailboxState::Unknown => return newer(),
            },
            None => return denied(),
        };
        // Last, as it is the provisioner's to mend: it forgets a tenant or an identity the
        // provider lost, and makes it again.
        let ready = Self::provisioned_in(txn, &outbound, STREAM)?.is_ok_and(|p| {
            let at_provider = p.identities.get(domain);
            at_provider.is_some_and(|i| i.dom_id == md.dom_id)
        });
        if !ready {
            return Ok(Err(Stop::wait(
                "the sender's domain is not ready to send yet; try again shortly",
            )));
        }
        Ok(Ok(LetterSender { outbound, mailbox }))
    }

    /// The project's outbound row, if it is approved for `tenant_id`, by both approvals.
    ///
    /// [`MailOutbound::approved`] takes a state from a newer build for a no. That is right for
    /// letting mail out, but no verdict on a letter: after a rollback it waits. A plain no from
    /// either approval is one whatever the other says.
    fn letters_approved_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        tenant_id: &str,
    ) -> Result<std::result::Result<MailOutbound, Stop>> {
        let projects = txn.open_table(PROJECTS)?;
        let approvals = txn.open_table(MAIL_APPROVALS)?;
        let outbounds = txn.open_table(MAIL_OUTBOUND)?;
        let outbound = Self::outbound_bound_in(&outbounds, &projects, &approvals, project_id)?
            .filter(|o| o.tenant_id == tenant_id);
        let approval = Self::approval_bound_in(&approvals, &projects, project_id)?
            .filter(|a| a.tenant_id == tenant_id);
        let (Some(outbound), Some(approval)) = (outbound, approval) else {
            return Ok(Err(Stop::not_approved()));
        };
        Ok(match (outbound.state, approval.state) {
            (OutboundState::Approved, MailApprovalState::Approved) => Ok(outbound),
            (OutboundState::Requested, _)
            | (_, MailApprovalState::Requested | MailApprovalState::Revoked) => {
                Err(Stop::not_approved())
            }
            (OutboundState::Unknown, _) | (_, MailApprovalState::Unknown) => Err(Stop::wait(
                "outbound mail can't be used at the moment; try again later",
            )),
        })
    }

    /// The project's mailbox that has exactly `address` (canonical), no `+tag`, whatever its state.
    ///
    /// `Err` if it isn't found and a row can't be read: that one may be it.
    fn mailbox_with_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        address: &str,
    ) -> Result<Option<Mailbox>> {
        let Some(plane) = Self::plane_bound_in(txn, project_id)? else {
            return Ok(None);
        };
        let (lo, hi) = under(&plane.mbx_id);
        let mut unreadable = false;
        for e in txn.open_table(MAILBOXES)?.range(lo.as_str()..hi.as_str())? {
            let (k, v) = e?;
            match decode::<Mailbox>(v.value()) {
                Ok(m) if m.has(address) => return Ok(Some(m)),
                Ok(_) => {}
                Err(e) => {
                    unreadable_row("mailbox", k.value(), &e);
                    unreadable = true;
                }
            }
        }
        anyhow::ensure!(
            !unreadable,
            "a mailbox of the sender's project can't be read"
        );
        Ok(None)
    }
}

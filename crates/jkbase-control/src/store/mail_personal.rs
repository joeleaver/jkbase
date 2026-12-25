//! Managed mailboxes: the gate of the `personal` stream, mail people write from their mailboxes
//! (docs/managed-mailboxes-design.md §6).
//!
//! **Off in every build:** the server names no mail VM to the edge while mailboxes are switched off
//! (`mail/attest.rs`), and no project has the stream's tenant at the provider, without which the
//! gate refuses. A send record, a day's counts, a pause or a provisioned row that names `personal`
//! can't be read by a build from before the stream, so nothing writes one before the switch.
//!
//! **Assume the mail VM is hostile** (P0-MBX-2). Its project comes from the server's own reading of
//! its address, and it can write only as an address in the host's list of that project's mailboxes,
//! within the host's caps. Aliases stay in that list when their domain is removed, so an address
//! counts only while its domain is verified and bound, asked in the same transaction.

use super::mail_domains::unreadable_row;
use super::mail_gateway::unauthorized;
use super::mail_marketing::keys_with_prefix;
use super::mail_sends::{canonical_recipients, decode, refuse, suppression_key};
use super::mailbox_plane::under;
use super::txn::ReadTxn;
use super::*;
use crate::mail::policy;
use jkbase_common::mail_edge::{
    Authorization, AuthorizeRequest, AuthorizeResponse, MAX_PERSONAL_MESSAGE_BYTES, RefusalCode,
    Stream,
};
use jkbase_common::vm_role::VmRole;
use std::collections::{BTreeMap, BTreeSet};

/// The `key_id` a mailbox's send records: it has no key. Real ones are `JKMK…`.
pub const MAILBOX_KEY_ID: &str = "mailbox";
/// This many hard bounces of one address within [`PERSONAL_BOUNCE_WINDOW_SECS`] refuse it: people
/// mistype, then correct.
pub const PERSONAL_BOUNCES_REFUSED: usize = 3;
pub const PERSONAL_BOUNCE_WINDOW_SECS: u64 = 7 * 86_400;
/// How long it is refused.
pub const PERSONAL_REFUSAL_SECS: u64 = 7 * 86_400;

/// One message from a project's mail VM.
pub(crate) struct PersonalSend<'a> {
    /// Whose mail VM it is, from the server's own reading of its address, never from the VM.
    pub project_id: &'a str,
    pub tenant_id: &'a str,
    /// The envelope sender. The mail server ties it to who signed in, but not the header.
    pub mail_from: &'a str,
    /// The single header `From` address.
    pub from: &'a str,
    /// The `Sender` header's address, if there is one.
    pub sender: Option<&'a str>,
    pub recipients: &'a [String],
    pub size: u64,
}

/// One address's hard bounces, never with a suppression's force ([`MAIL_PERSONAL_BOUNCES`]).
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Bounces {
    /// When, oldest first; those of the window only.
    #[serde(default)]
    at: Vec<u64>,
    #[serde(default)]
    refused_until: u64,
}

impl Bounces {
    fn refused(&self, now: u64) -> Option<u64> {
        (now < self.refused_until).then_some(self.refused_until)
    }

    /// Bounces of the window, as of `now`.
    fn recent(&mut self, now: u64) {
        self.at
            .retain(|t| now < t.saturating_add(PERSONAL_BOUNCE_WINDOW_SECS));
    }

    /// One more. While refused nothing is added: what bounces then was sent before, and must not
    /// make the refusal longer.
    fn add(&mut self, now: u64) {
        if self.refused(now).is_some() {
            return;
        }
        self.recent(now);
        self.at.push(now);
        if self.at.len() >= PERSONAL_BOUNCES_REFUSED {
            self.at.clear();
            self.refused_until = now.saturating_add(PERSONAL_REFUSAL_SECS);
        }
    }
}

impl Store {
    /// One letter from a mail VM, `ctx.gateway`: whose it is comes from the address the server
    /// attested, resolved again in the transaction that admits the letter, and never from `req`,
    /// where a stream, key or list that isn't a letter's is refused. No other VM is let in.
    pub fn authorize_letter(
        &self,
        req: &AuthorizeRequest,
        ctx: AuthorizeCtx<'_>,
    ) -> Result<AuthorizeResponse> {
        let txn = self.db.begin_write()?;
        let not_a_mail_vm = "letters are open only to a project's mail VM";
        let Some(peer) = &ctx.gateway else {
            return Ok(unauthorized(not_a_mail_vm));
        };
        let owner = match Self::peer_in(&txn, peer, ctx.host_id)? {
            Ok(o) => o,
            Err(refusal) => return Ok(refusal),
        };
        match owner.role {
            VmRole::Mail => {}
            VmRole::App | VmRole::Db => return Ok(unauthorized(not_a_mail_vm)),
        }
        // An edge from before letters asks for an app's stream, and would send a copy each.
        if req.stream != Stream::Personal {
            return Ok(refuse(
                RefusalCode::StreamUnavailable,
                "mail from a mailbox can't be taken yet; try again later",
            ));
        }
        if req.key_secret.is_some() || req.list.is_some() {
            return Ok(unauthorized("a mail VM has no mail key and no list"));
        }
        let send = PersonalSend {
            project_id: &owner.project_id,
            tenant_id: &owner.tenant_id,
            // Without one, as for the null sender, nothing equals `From`.
            mail_from: req.mail_from.as_deref().unwrap_or_default(),
            from: &req.from,
            sender: req.sender.as_deref(),
            recipients: &req.recipients,
            size: req.size,
        };
        Self::personal_gate(txn, &send, ctx.mail_suffix, ctx.burst, ctx.now)
    }

    /// The gate alone, for a sender named by the test.
    #[cfg(test)]
    pub(crate) fn authorize_personal_send(
        &self,
        send: &PersonalSend<'_>,
        mail_suffix: &str,
        burst: &mut dyn FnMut(&str) -> bool,
        now: u64,
    ) -> Result<AuthorizeResponse> {
        Self::personal_gate(self.db.begin_write()?, send, mail_suffix, burst, now)
    }

    /// The gate for one message of the `personal` stream, and its reservation, in `txn`, which it
    /// commits. As [`Store::authorize_mail_send`], but the sender is a mailbox, the caps are
    /// the stream's own, and another stream's suppressions don't count: what somebody thinks of a
    /// newsletter isn't about letters.
    ///
    /// What passes by itself (mailboxes being switched on or off, a stream the provider doesn't
    /// have yet) is a refusal to try again after, so the mail server keeps the letter.
    fn personal_gate(
        txn: WriteTxn,
        send: &PersonalSend<'_>,
        mail_suffix: &str,
        burst: &mut dyn FnMut(&str) -> bool,
        now: u64,
    ) -> Result<AuthorizeResponse> {
        const STREAM: Stream = Stream::Personal;
        let project_id = send.project_id;
        let outbound = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            project_id,
        )?;
        let Some(mut outbound) = outbound.filter(|o| o.approved() && o.tenant_id == send.tenant_id)
        else {
            return Ok(refuse(
                RefusalCode::NotApproved,
                "outbound mail is not approved for this project",
            ));
        };
        let on = Self::plane_bound_in(&txn, project_id)?.is_some_and(|p| {
            matches!(
                p.state,
                PlaneState::Starting | PlaneState::On | PlaneState::Upgrading
            )
        });
        if !on {
            return Ok(refuse(
                RefusalCode::StreamUnavailable,
                "this project's mailboxes are not on",
            ));
        }
        if let Some(refusal) = Self::paused_in(&txn, &outbound, STREAM)? {
            return Ok(refusal);
        }
        let provisioned = match Self::provisioned_in(&txn, &outbound, STREAM)? {
            Ok(p) => p,
            Err(_) => {
                return Ok(refuse(
                    RefusalCode::StreamUnavailable,
                    "outbound mail is approved but not ready yet; try again shortly",
                ));
            }
        };
        // Who: one address in every place that names a sender, and a mailbox's.
        let from = policy::outbound_address(send.from);
        let others = std::iter::once(send.mail_from).chain(send.sender);
        let Some(from) = from.filter(|f| {
            others
                .into_iter()
                .all(|a| policy::outbound_address(a).as_ref() == Some(f))
        }) else {
            return Ok(refuse(
                RefusalCode::FromNotAllowed,
                "From, Sender and the envelope sender must be the same address",
            ));
        };
        let verified: Vec<String> = Self::own_domains_in(&txn, project_id, STREAM)?
            .into_iter()
            .map(|md| md.domain)
            .collect();
        let mailbox = match policy::sending_domain(&from, &verified, mail_suffix) {
            Some(_) => Self::mailbox_sender_in(&txn, project_id, &from, &verified)?,
            None => None,
        };
        let Some(mailbox) = mailbox else {
            return Ok(refuse(
                RefusalCode::FromNotAllowed,
                format!("'{from}' is not an address of a mailbox that can send"),
            ));
        };
        let sendable = Self::sendable_domains_in(&txn, project_id, STREAM, &provisioned)?;
        if policy::sending_domain(&from, &sendable, mail_suffix).is_none() {
            return Ok(refuse(
                RefusalCode::StreamUnavailable,
                format!("the domain of '{from}' is not ready to send yet; try again shortly"),
            ));
        }
        let recipients = match canonical_recipients(send.recipients) {
            Ok(r) => r,
            Err(why) => return Ok(refuse(RefusalCode::BadRecipients, why)),
        };
        // `RCPT` has refused these one by one ([`Self::personal_refusal`]). One that came to be
        // refused since then refuses the message: nobody may think it went.
        for r in &recipients {
            if Self::personal_refusal_in(&txn, &outbound.mail_id, r, now)?.is_some() {
                return Ok(refuse(
                    RefusalCode::Suppressed,
                    format!("mail to '{r}' has bounced too often; try again in a few days"),
                ));
            }
        }
        if send.size == 0 || send.size > MAX_PERSONAL_MESSAGE_BYTES {
            return Ok(refuse(
                RefusalCode::TooLarge,
                format!("a message must be 1 to {MAX_PERSONAL_MESSAGE_BYTES} bytes"),
            ));
        }
        let n = recipients.len() as u64;
        let quota = match Self::reserve_in(&txn, &outbound, STREAM, n, now, burst)? {
            Ok(q) => q,
            Err(refusal) => return Ok(refusal),
        };
        if outbound.personal_warmup_start.is_none() {
            outbound.restart_warmup(STREAM, now);
            txn.open_table(MAIL_OUTBOUND)?
                .insert(project_id, serde_json::to_vec(&outbound)?.as_slice())?;
        }
        let rec = SendRecord {
            send_id: auth::generate_mail_send_id(),
            project_id: project_id.to_string(),
            tenant_id: outbound.tenant_id.clone(),
            mail_id: outbound.mail_id.clone(),
            key_id: MAILBOX_KEY_ID.to_string(),
            stream: STREAM,
            list: None,
            from,
            sender: None,
            recipients,
            suppressed: Vec::new(),
            sent: BTreeMap::new(),
            unsent: BTreeMap::new(),
            size: send.size,
            created_unix: now,
            state: SendState::Authorized,
            outcomes: BTreeSet::new(),
            mailbox: Some(mailbox),
        };
        Self::add_send_in(&txn, &rec)?;
        txn.commit()?;
        let tenant = outbound.provider_tenant(STREAM);
        Ok(AuthorizeResponse::Authorized(Authorization {
            send_id: rec.send_id,
            tenant_id: rec.tenant_id,
            project_id: rec.project_id,
            configuration_set: tenant.clone(),
            provider_tenant: tenant,
            queued_bytes_max: quota.mail_queued_bytes_max,
            unsubscribe: None,
        }))
    }

    /// The id of the project's mailbox that may write as `address` (canonical) now: an active one
    /// that has exactly this address, no `+tag`, on one of `verified`, the domains that are
    /// verified and bound in this transaction. A suspended one can't sign in, so it can't write.
    ///
    /// `Err` if it isn't found and a row can't be read: that one may be it.
    pub(super) fn mailbox_sender_in(
        txn: &impl ReadTxn,
        project_id: &str,
        address: &str,
        verified: &[String],
    ) -> Result<Option<String>> {
        // The domain itself: a mailbox is never on a name below it.
        let ours = address
            .rsplit_once('@')
            .is_some_and(|(_, d)| verified.iter().any(|v| v == d));
        let plane = match ours {
            true => Self::plane_bound_in(txn, project_id)?,
            false => None,
        };
        let Some(plane) = plane else {
            return Ok(None);
        };
        let (lo, hi) = under(&plane.mbx_id);
        let mut unreadable = false;
        for e in txn.read_table(MAILBOXES)?.range(lo.as_str()..hi.as_str())? {
            let (k, v) = e?;
            match decode::<Mailbox>(v.value()) {
                Ok(m) if m.has(address) => {
                    return Ok((m.state == MailboxState::Active).then_some(m.id));
                }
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

    /// Until when `project_id`'s mailboxes can't write to `address`, for the answer at `RCPT`:
    /// `550` for this recipient, and the rest go.
    pub fn personal_refusal(
        &self,
        project_id: &str,
        address: &str,
        now: u64,
    ) -> Result<Option<u64>> {
        let (Some(o), Some(address)) = (
            self.get_mail_outbound(project_id)?,
            policy::outbound_address(address),
        ) else {
            return Ok(None);
        };
        Self::personal_refusal_in(&self.db.begin_read()?, &o.mail_id, &address, now)
    }

    pub(super) fn personal_refusal_in(
        txn: &impl ReadTxn,
        mail_id: &str,
        address: &str,
        now: u64,
    ) -> Result<Option<u64>> {
        let key = suppression_key(mail_id, address);
        match txn.read_table(MAIL_PERSONAL_BOUNCES)?.get(key.as_str())? {
            Some(v) => Ok(decode::<Bounces>(v.value())?.refused(now)),
            None => Ok(None),
        }
    }

    /// A letter to `address` bounced for good.
    pub(super) fn add_personal_bounce_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        address: &str,
        now: u64,
    ) -> Result<()> {
        let key = suppression_key(mail_id, address);
        let mut t = txn.open_table(MAIL_PERSONAL_BOUNCES)?;
        let mut b: Bounces = match t.get(key.as_str())? {
            Some(v) => decode(v.value())?,
            None => Bounces::default(),
        };
        b.add(now);
        t.insert(key.as_str(), serde_json::to_vec(&b)?.as_slice())?;
        Ok(())
    }

    pub(super) fn drop_personal_bounces_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
    ) -> Result<()> {
        let mut t = txn.open_table(MAIL_PERSONAL_BOUNCES)?;
        for k in keys_with_prefix(&t, mail_id)? {
            t.remove(k.as_str())?;
        }
        Ok(())
    }

    /// Bounces that count for nothing any more, whoever's: so a deleted project's go too, within
    /// two weeks. A row this build can't read stays.
    pub(super) fn gc_personal_bounces_in(txn: &redb::WriteTransaction, now: u64) -> Result<usize> {
        let mut t = txn.open_table(MAIL_PERSONAL_BOUNCES)?;
        let mut spent = Vec::new();
        for e in t.iter()? {
            let (k, v) = e?;
            match decode::<Bounces>(v.value()) {
                Ok(mut b) => {
                    b.recent(now);
                    if b.at.is_empty() && b.refused(now).is_none() {
                        spent.push(k.value().to_string());
                    }
                }
                Err(e) => unreadable_row("personal bounces", k.value(), &e),
            }
        }
        for k in &spent {
            t.remove(k.as_str())?;
        }
        Ok(spent.len())
    }
}

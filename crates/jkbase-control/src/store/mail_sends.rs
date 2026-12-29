//! Managed mail (M2): the outbound policy gate and send ledger (design §4(d), §4(f), §4(j)).
//!
//! [`Store::authorize_mail_send`] is the whole gate, in one write transaction so no check can be
//! raced by the write that would have failed it: key or gateway address (`mail_gateway.rs`) → owner re-bind → approval → pauses → stream
//! → From/Sender alignment (P0-MAIL-2) → recipients → suppression → size → caps → reservation.
//! The edge then reports what the provider did with each recipient's copy (`mail_reports.rs`), and
//! every provider event is attributed to a project only through the
//! provider message id recorded at `submitted` (P0-MAIL-9) — see `mail_events.rs`.
//!
//! The ledger holds envelope metadata only (ids, envelope from/to, size, status, provider id,
//! times), kept 30 days (§4(j)). Counters and suppression are keyed by the outbound `mail_id`, so a
//! project re-created under the same slug inherits none of them.
//!
//! Mail people write from their mailboxes has a gate of its own (`mail_personal.rs`), which shares
//! this one's approval, pauses, caps and ledger.

use super::mail_unsub::unsub_headers;
use super::*;
use crate::mail::policy::{self, day_of};
use jkbase_common::mail_edge::{
    Authorization, AuthorizeRequest, AuthorizeResponse, MAX_MESSAGE_BYTES, MAX_RECIPIENTS, Refusal,
    RefusalCode, Stream,
};
use jkbase_common::mail_marketing::{MAX_LIST_LEN, valid_list};
use std::collections::{BTreeMap, BTreeSet};

/// How long a send record (envelope metadata) is kept (§4(j)).
pub const SEND_RETENTION_SECS: u64 = 30 * 86_400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SendState {
    /// Reserved against the caps; the edge is spooling it or still has copies to send.
    Authorized,
    /// Finished, and the provider accepted at least one copy (`sent` and `unsent` say which).
    Submitted { at: u64 },
    /// Finished with nothing sent: refused by the provider, dropped by the pre-submit check, or
    /// expired in the spool.
    Failed { reason: String, at: u64 },
    /// The edge couldn't spool it; the reservation was returned and nothing was sent.
    Released { at: u64 },
    #[serde(other)]
    Unknown,
}

/// One send, as the owner's log shows it. No subject, no body, no headers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendRecord {
    pub send_id: String,
    pub project_id: String,
    pub tenant_id: String,
    pub mail_id: String,
    pub key_id: String,
    pub stream: Stream,
    /// The marketing list (`None` on the transactional stream).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<String>,
    pub from: String,
    /// The `Sender` the gate allowed, if any; re-checked with `from` before every attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    /// Envelope recipients, case-folded and deduplicated.
    pub recipients: Vec<String>,
    /// Recipients taken off `recipients` because they were suppressed while the send waited in
    /// the spool ([`Store::check_mail_send`]). Never sent to, metered, or put back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suppressed: Vec<String>,
    /// Recipient → the provider's id for their copy. Each recipient gets their own submission, so
    /// an event's id names one person and a complaint can't be pinned on anyone else. On the
    /// `personal` stream one submission carries them all, under one id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sent: BTreeMap<String, String>,
    /// Recipient → why their copy will never go. Their reservation has been returned.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unsent: BTreeMap<String, String>,
    pub size: u64,
    pub created_unix: u64,
    #[serde(flatten)]
    pub state: SendState,
    /// Per-recipient outcomes seen so far, `kind:address` (`delivery`, `bounce`, `complaint`):
    /// each (kind, recipient) is counted toward metering and the gate at most once, whatever the
    /// provider re-sends. And [`LETTER_NOTICED`], which no provider said.
    #[serde(default)]
    pub outcomes: BTreeSet<String>,
    /// On the `personal` stream, the id of the mailbox that wrote it: an address can move to a
    /// colleague, who must not get its failure notices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailbox: Option<String>,
    /// Why it hasn't gone yet, while there is something to say; gone once the send is finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<Waiting>,
}

impl SendRecord {
    /// Whether `recipient`'s copy is still to be sent.
    pub(super) fn awaits(&self, recipient: &str) -> bool {
        self.recipients.iter().any(|r| r == recipient)
            && !self.sent.contains_key(recipient)
            && !self.unsent.contains_key(recipient)
    }

    /// The recipients whose copy is still to be sent.
    pub(super) fn remaining(&self) -> Vec<String> {
        let mut v = self.recipients.clone();
        v.retain(|r| self.awaits(r));
        v
    }

    /// Who the provider's `provider_message_id` was sent to: one recipient, but on `personal`.
    pub(super) fn recipients_of(&self, provider_message_id: &str) -> BTreeSet<String> {
        self.sent
            .iter()
            .filter(|(_, id)| *id == provider_message_id)
            .map(|(r, _)| r.clone())
            .collect()
    }
}

/// One stream's counts for one UTC day (recipients).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamDay {
    pub sent: u64,
    pub hard_bounces: u64,
    pub complaints: u64,
    /// jkbase's re-subscribe confirmations on this project's marketing tenant (§4(l)): counted by
    /// the gate, never shown to the owner.
    #[serde(default)]
    pub conf_sent: u64,
    #[serde(default)]
    pub conf_hard_bounces: u64,
    #[serde(default)]
    pub conf_complaints: u64,
}

/// One project's (by `mail_id`) day: what is reserved against the daily cap, and per-stream counts
/// for the reputation gate. Transactional and marketing share the cap (§4(f)).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MailDay {
    pub reserved: u64,
    /// The `personal` stream's own: a newsletter can't use up what people may write, nor a hacked
    /// mailbox the app's receipts.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub personal_reserved: u64,
    #[serde(default)]
    pub streams: BTreeMap<Stream, StreamDay>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl MailDay {
    /// What is reserved against the daily cap `stream` counts toward.
    pub(super) fn reserved_mut(&mut self, stream: Stream) -> &mut u64 {
        match stream {
            Stream::Transactional | Stream::Marketing => &mut self.reserved,
            Stream::Personal => &mut self.personal_reserved,
        }
    }
}

/// Outcome of a `release` / `submitted` / `failed` report.
#[derive(Debug, PartialEq, Eq)]
pub enum ReportOutcome {
    Applied,
    /// Already in that state (a retried report).
    AlreadyDone,
    /// No such send, or it's in a state that report can't follow.
    Rejected,
}

pub(super) fn decode<T: serde::de::DeserializeOwned>(v: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(v)?)
}

pub(super) fn day_key(mail_id: &str, day: u64) -> String {
    format!("{mail_id}:{day:010}")
}

pub(super) fn suppression_key(mail_id: &str, folded: &str) -> String {
    format!("{mail_id}:{folded}")
}

fn index_key(project_id: &str, created: u64, send_id: &str) -> String {
    format!("{project_id}:{created:020}:{send_id}")
}

pub(super) fn refuse(code: RefusalCode, message: impl Into<String>) -> AuthorizeResponse {
    AuthorizeResponse::Refused(Refusal {
        code,
        message: message.into(),
    })
}

/// Envelope recipients: 1..=50, canonical, sorted and each once; or why not.
pub(super) fn canonical_recipients(asked: &[String]) -> std::result::Result<Vec<String>, String> {
    let mut recipients = Vec::with_capacity(asked.len());
    for r in asked {
        let Some(c) = policy::outbound_address(r) else {
            return Err(format!("'{r}' is not a valid address"));
        };
        recipients.push(c);
    }
    recipients.sort();
    recipients.dedup();
    if recipients.is_empty() || recipients.len() > MAX_RECIPIENTS {
        return Err(format!("a message needs 1 to {MAX_RECIPIENTS} recipients"));
    }
    Ok(recipients)
}

/// Inputs of the gate that aren't in the store.
pub struct AuthorizeCtx<'a> {
    pub now: u64,
    /// jkbase's own mail zone (`m.{domain}`): never a From domain.
    pub mail_suffix: &'a str,
    /// The edge's web host (`mail.{domain}`): marketing messages' one-click unsubscribe link.
    pub web_host: &'a str,
    /// Whether jkbase's inbound MX receives the mailto unsubscribe address (M4): only then do
    /// marketing messages name it.
    pub mailto: bool,
    /// This host's id: a gateway submission's source address resolves only among this host's VM
    /// allocations ([R3]; empty on single-node, which matches every allocation).
    pub host_id: &'a str,
    /// A gateway submission's peer, from the server's own ticket book (`crate::mail::attest`):
    /// the only way a send is named by an address. `None` on an API send.
    pub gateway: Option<GatewayPeer>,
    /// The in-memory per-minute burst limiter, asked last (so a refusal for any other reason
    /// spends no burst): `true` = room, and the message is counted.
    pub burst: &'a mut dyn FnMut(&str) -> bool,
}

impl Store {
    /// The policy gate (design §4(d) steps 1–5) and reservation, in one write transaction.
    pub fn authorize_mail_send(
        &self,
        req: &AuthorizeRequest,
        ctx: AuthorizeCtx<'_>,
    ) -> Result<AuthorizeResponse> {
        let now = ctx.now;
        let txn = self.db.begin_write()?;
        // 1. Who: the key, re-bound to the project's current owner; or, on a gateway
        //    submission, the app VM at the source address (with its optional key) (D5).
        let principal = match Self::send_principal_in(&txn, req, ctx.gateway.as_ref(), ctx.host_id)?
        {
            Ok(p) => p,
            Err(refusal) => return Ok(refusal),
        };
        let project_id = principal.project_id.as_str();
        // 2. Approval (D11).
        let outbound = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            project_id,
        )?;
        let Some(outbound) =
            outbound.filter(|o| o.approved() && o.tenant_id == principal.tenant_id)
        else {
            return Ok(refuse(
                RefusalCode::NotApproved,
                "outbound mail is not approved for this project",
            ));
        };
        // 3. Pauses: global, project, stream.
        if let Some(paused) = Self::paused_in(&txn, &outbound, req.stream)? {
            return Ok(AuthorizeResponse::Refused(paused));
        }
        // 4. The stream's shape (§4(l)): a marketing message names its list and goes to exactly
        //    one recipient (its unsubscribe link is that recipient's); a transactional one has no
        //    list.
        match (req.stream, req.list.as_deref()) {
            (Stream::Transactional, None) => {}
            (Stream::Transactional, Some(_)) => {
                return Ok(refuse(
                    RefusalCode::BadList,
                    "`list` is only for the marketing stream",
                ));
            }
            (Stream::Marketing, Some(l)) if valid_list(l) => {}
            // Only a mail VM sends on it, through its own gate: nothing in a request asks for it.
            (Stream::Personal, _) => {
                return Ok(refuse(
                    RefusalCode::StreamUnavailable,
                    "the personal stream is only for mail from the project's mailboxes",
                ));
            }
            (Stream::Marketing, _) => {
                return Ok(refuse(
                    RefusalCode::BadList,
                    format!(
                        "a marketing message needs a `list`: 1 to {MAX_LIST_LEN} of a-z, 0-9, '-', '_'"
                    ),
                ));
            }
        }
        // 5. From (and Sender) within a verified, still-bound mail domain whose provider identity
        //    exists (P0-MAIL-2). This check is the only barrier between projects' domains.
        let provisioned = match Self::provisioned_in(&txn, &outbound, req.stream)? {
            Ok(p) => p,
            Err(refusal) => return Ok(refusal),
        };
        let verified = Self::sendable_domains_in(&txn, project_id, Some(&provisioned))?;
        let aligned = |addr: &str| {
            policy::outbound_address(addr)
                .filter(|a| policy::sending_domain(a, &verified, ctx.mail_suffix).is_some())
        };
        let not_ours = |addr: &str| {
            refuse(
                RefusalCode::FromNotAllowed,
                format!("'{addr}' is not on one of this project's verified mail domains"),
            )
        };
        let Some(from) = aligned(&req.from) else {
            return Ok(not_ours(&req.from));
        };
        let sender = match req.sender.as_deref() {
            None => None,
            Some(s) => match aligned(s) {
                Some(a) => Some(a),
                None => return Ok(not_ours(s)),
            },
        };
        // 6. Recipients: 1..=50, canonical (re-derived here, never trusted from the edge: every
        //    suppression, unsubscribe and event match is keyed by it), deduplicated, none
        //    suppressed.
        let recipients = match canonical_recipients(&req.recipients) {
            Ok(r) => r,
            Err(why) => return Ok(refuse(RefusalCode::BadRecipients, why)),
        };
        if req.stream == Stream::Marketing && recipients.len() != 1 {
            return Ok(refuse(
                RefusalCode::BadRecipients,
                "a marketing message goes to exactly one recipient",
            ));
        }
        {
            let suppression = txn.open_table(MAIL_SUPPRESSION)?;
            for r in &recipients {
                if let Some(v) = suppression.get(suppression_key(&outbound.mail_id, r).as_str())? {
                    let s: Suppression = decode(v.value())?;
                    return Ok(refuse(
                        RefusalCode::Suppressed,
                        format!(
                            "'{r}' is on this project's suppression list ({})",
                            s.reason.as_str()
                        ),
                    ));
                }
            }
        }
        // 6b. The recipient's unsubscribes (P0-MAIL-11): checked on every marketing send.
        if let Some(list) = req.list.as_deref()
            && let Some(what) =
                Self::unsub_blocks_in(&txn, &outbound.mail_id, &recipients[0], list)?
        {
            return Ok(refuse(
                RefusalCode::Unsubscribed,
                format!("'{}' unsubscribed from {what}", recipients[0]),
            ));
        }
        // 7. Size (D9).
        if req.size == 0 || req.size > MAX_MESSAGE_BYTES {
            return Ok(refuse(
                RefusalCode::TooLarge,
                format!("a message must be 1 to {MAX_MESSAGE_BYTES} bytes"),
            ));
        }
        // 8, 9. Caps, and the reservation.
        let n = recipients.len() as u64;
        let quota = match Self::reserve_in(&txn, &outbound, req.stream, n, now, ctx.burst)? {
            Ok(q) => q,
            Err(refusal) => return Ok(refusal),
        };
        let rec = SendRecord {
            send_id: auth::generate_mail_send_id(),
            project_id: project_id.to_string(),
            tenant_id: principal.tenant_id.clone(),
            mail_id: outbound.mail_id.clone(),
            key_id: principal.key_id.clone(),
            stream: req.stream,
            list: req.list.clone(),
            from,
            sender,
            recipients,
            suppressed: Vec::new(),
            sent: BTreeMap::new(),
            unsent: BTreeMap::new(),
            size: req.size,
            created_unix: now,
            state: SendState::Authorized,
            outcomes: BTreeSet::new(),
            mailbox: None,
            waiting: None,
        };
        Self::add_send_in(&txn, &rec)?;
        // The unsubscribe link (marketing), or the bulk-on-transactional count.
        let from_domain = rec.from.rsplit_once('@').map(|(_, d)| d.to_string());
        let unsubscribe = match req.list.as_deref() {
            Some(list) => {
                let mk = Self::mk_or_create_in(&txn, &outbound.mail_id, project_id)?;
                let token = Self::mint_unsub_token_in(
                    &txn,
                    &mk,
                    list,
                    &rec.recipients[0],
                    from_domain.as_deref().unwrap_or_default(),
                    now,
                )?;
                Some(unsub_headers(
                    &token,
                    ctx.web_host,
                    ctx.mailto.then_some(ctx.mail_suffix),
                ))
            }
            None => {
                if let Some(hash) = req.body_hash.as_deref() {
                    Self::count_tx_body_in(&txn, &outbound.mail_id, project_id, hash, n, now)?;
                }
                None
            }
        };
        txn.commit()?;
        let tenant = outbound.provider_tenant(req.stream);
        Ok(AuthorizeResponse::Authorized(Authorization {
            send_id: rec.send_id,
            tenant_id: principal.tenant_id.clone(),
            project_id: project_id.to_string(),
            configuration_set: tenant.clone(),
            provider_tenant: tenant,
            queued_bytes_max: quota.mail_queued_bytes_max,
            unsubscribe,
        }))
    }

    /// The gate's step 3: the pause that stops `stream` now, as its refusal.
    pub(super) fn paused_in(
        txn: &redb::WriteTransaction,
        outbound: &MailOutbound,
        stream: Stream,
    ) -> Result<Option<Refusal>> {
        let paused = |message: String| Refusal {
            code: RefusalCode::Paused,
            message,
        };
        let global: GlobalOutbound = match txn.open_table(MAIL_GLOBAL)?.get("outbound")? {
            Some(v) => decode(v.value())?,
            None => GlobalOutbound::default(),
        };
        if global.paused.is_some() {
            return Ok(Some(paused("outbound mail is paused platform-wide".into())));
        }
        Ok(outbound
            .pause_for(stream)
            .map(|p| paused(pause_message(stream, p))))
    }

    /// What the provider has for the project, `stream`'s tenant included. For `personal`, only the
    /// identities it takes letters from.
    pub(super) fn provisioned_in(
        txn: &redb::WriteTransaction,
        outbound: &MailOutbound,
        stream: Stream,
    ) -> Result<std::result::Result<MailProvisioned, AuthorizeResponse>> {
        let row: Option<MailProvisioned> = match txn
            .open_table(MAIL_PROVISIONED)?
            .get(outbound.mail_id.as_str())?
        {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        Ok(row
            .filter(|p| p.project_id == outbound.project_id && p.streams.contains(&stream))
            .map(|mut p| {
                if stream == Stream::Personal {
                    let ready = |d: &String| p.personal_ready(d);
                    let waiting: Vec<_> =
                        p.identities.keys().filter(|d| !ready(d)).cloned().collect();
                    waiting.iter().for_each(|d| p.forget_identity(d));
                }
                p
            })
            .ok_or_else(|| {
                refuse(
                    RefusalCode::NotApproved,
                    "outbound mail is approved but not ready yet; try again shortly",
                )
            }))
    }

    /// The gate's last steps: the caps, then `n` recipients reserved against them. Nothing is
    /// written on a refusal. The project's limits come back.
    pub(super) fn reserve_in(
        txn: &redb::WriteTransaction,
        outbound: &MailOutbound,
        stream: Stream,
        n: u64,
        now: u64,
        burst: &mut dyn FnMut(&str) -> bool,
    ) -> Result<std::result::Result<QuotaLimits, AuthorizeResponse>> {
        let project_id = outbound.project_id.as_str();
        // 8. Caps. Mail bytes count toward bandwidth (§4(i)), so a project blocked for bandwidth
        // sends nothing; then the daily cap (recipients, warm-up), then the burst.
        if let Some(v) = txn.open_table(QUOTA_STATUS)?.get(project_id)?
            && decode::<QuotaStatus>(v.value())?.bandwidth_blocked
        {
            return Ok(Err(refuse(
                RefusalCode::RateLimited,
                "the project's monthly bandwidth quota is used up".to_string(),
            )));
        }
        let quota: QuotaLimits = match txn.open_table(QUOTAS)?.get(project_id)? {
            Some(v) => decode(v.value())?,
            None => DEFAULT_QUOTA,
        };
        let warmup = outbound.warmup_for(stream);
        let cap = policy::effective_daily_cap(quota.mail_sent_per_day, warmup, now);
        let today = day_of(now);
        let dk = day_key(&outbound.mail_id, today);
        let mut day: MailDay = match txn.open_table(MAIL_DAILY)?.get(dk.as_str())? {
            Some(v) => decode(v.value())?,
            None => MailDay::default(),
        };
        let reserved = day.reserved_mut(stream);
        if reserved.saturating_add(n) > cap {
            return Ok(Err(refuse(
                RefusalCode::RateLimited,
                format!(
                    "daily send cap reached ({} of {cap} recipients today, UTC)",
                    *reserved
                ),
            )));
        }
        // `personal` has a minute of its own, as it has a day of its own.
        let sender = match stream {
            Stream::Transactional | Stream::Marketing => outbound.mail_id.clone(),
            Stream::Personal => outbound.provider_tenant(stream),
        };
        if !burst(&sender) {
            return Ok(Err(refuse(
                RefusalCode::RateLimited,
                format!(
                    "more than {} messages in a minute",
                    policy::BURST_PER_MINUTE
                ),
            )));
        }
        // 9. Reserve.
        *reserved += n;
        txn.open_table(MAIL_DAILY)?
            .insert(dk.as_str(), serde_json::to_vec(&day)?.as_slice())?;
        Ok(Ok(quota))
    }

    /// The mail domains an app of `project_id` may send from now: verified, still bound, and
    /// registered with the provider (in `provisioned`; `None` doesn't ask). Never the platform's own, which is for
    /// people ([`Self::letter_sender_in`]): an app that could use it could write as any customer's
    /// `<name>.<platform>` too, since an app's sender may be below its mail domain.
    pub(super) fn sendable_domains_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        provisioned: Option<&MailProvisioned>,
    ) -> Result<Vec<String>> {
        let index = txn.open_table(MAIL_DOMAINS_BY_PROJECT)?;
        let mail = txn.open_table(MAIL_DOMAINS)?;
        let domains = txn.open_table(DOMAINS)?;
        let projects = txn.open_table(PROJECTS)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for entry in index.range(lo.as_str()..hi.as_str())? {
            let (_k, v) = entry?;
            let domain = String::from_utf8_lossy(v.value()).into_owned();
            let Some(row) = mail.get(domain.as_str())? else {
                continue;
            };
            let md: MailDomain = decode(row.value())?;
            if md.project_id == project_id
                && md.status == MailDomainStatus::Verified
                && app_bound_in(&domains, &projects, &md)?
                && provisioned.is_none_or(|p| {
                    let id = p.identities.get(&md.domain);
                    id.is_some_and(|i| i.dom_id == md.dom_id)
                })
            {
                out.push(md.domain);
            }
        }
        Ok(out)
    }

    pub(super) fn put_send_in(txn: &redb::WriteTransaction, rec: &SendRecord) -> Result<()> {
        txn.open_table(MAIL_SENDS)?
            .insert(rec.send_id.as_str(), serde_json::to_vec(rec)?.as_slice())?;
        Ok(())
    }

    /// A new send: its record, and its line in the project's log.
    pub(super) fn add_send_in(txn: &redb::WriteTransaction, rec: &SendRecord) -> Result<()> {
        Self::put_send_in(txn, rec)?;
        txn.open_table(MAIL_SENDS_BY_PROJECT)?.insert(
            index_key(&rec.project_id, rec.created_unix, &rec.send_id).as_str(),
            rec.send_id.as_bytes(),
        )?;
        Ok(())
    }

    pub(super) fn get_send_in(
        txn: &impl super::txn::ReadTxn,
        send_id: &str,
    ) -> Result<Option<SendRecord>> {
        match txn.read_table(MAIL_SENDS)?.get(send_id)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    pub fn get_mail_send(&self, send_id: &str) -> Result<Option<SendRecord>> {
        let txn = self.db.begin_read()?;
        match txn.open_table(MAIL_SENDS)?.get(send_id)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    pub(super) fn bump_day_in(
        txn: &redb::WriteTransaction,
        mail_id: &str,
        day: u64,
        stream: Stream,
        f: impl FnOnce(&mut StreamDay),
    ) -> Result<()> {
        let dk = day_key(mail_id, day);
        let mut daily = txn.open_table(MAIL_DAILY)?;
        let mut d: MailDay = match daily.get(dk.as_str())? {
            Some(v) => decode(v.value())?,
            None => MailDay::default(),
        };
        f(d.streams.entry(stream).or_default());
        daily.insert(dk.as_str(), serde_json::to_vec(&d)?.as_slice())?;
        Ok(())
    }
}

pub(crate) fn pause_message(stream: Stream, p: &Pause) -> String {
    match p.cause {
        PauseCause::Admin => "outbound mail is paused for this project by the operator".to_string(),
        PauseCause::GateBounces => format!(
            "the {} stream is paused: hard-bounce rate over 3%",
            stream.as_str()
        ),
        PauseCause::GateComplaints => format!(
            "the {} stream is paused: complaint rate over 0.08%",
            stream.as_str()
        ),
    }
}

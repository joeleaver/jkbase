//! Managed mail (M2): outbound approval and pause state (design §4(f), D11), and what has been
//! provisioned at the delivery provider for each approved project.
//!
//! Outbound is off for every project until an admin approves it. Approval mints the project's
//! `mail_id`: a random id that names its provider tenants (`prj-<mail_id>-tx`) and keys its gate
//! counters and suppression list. Nothing tenant-chosen ever reaches a provider resource name, and
//! a project deleted and re-registered under the same slug (by anyone) starts with a new `mail_id`
//! — no inherited reputation, suppression list or provider tenant — and needs approving again.

use super::*;
use jkbase_common::mail_edge::Stream;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutboundState {
    /// The tenant asked (`jkbase mail outbound request`); nothing is published or provisioned.
    Requested,
    /// An admin approved it: DNS is published, the provider is provisioned, sends pass the gate.
    Approved,
    /// Written by a newer binary: treated as not approved.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseCause {
    /// An admin's kill switch.
    Admin,
    /// The reputation gate: hard bounces over 3% in the window.
    GateBounces,
    /// The reputation gate: complaints over 0.08% in the window.
    GateComplaints,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Pause {
    pub cause: PauseCause,
    pub at: u64,
    /// Admin's note, or the counts that tripped the gate. Never message content.
    #[serde(default)]
    pub note: String,
}

/// A project's outbound record. `tenant_id`-bound like every mail row: it counts only while the
/// project is still that tenant's.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailOutbound {
    pub project_id: String,
    pub tenant_id: String,
    pub mail_id: String,
    pub state: OutboundState,
    #[serde(default)]
    pub request_note: String,
    pub requested_unix: u64,
    #[serde(default)]
    pub approved_unix: Option<u64>,
    /// Warm-up clock (§4(f)): the cap doubles per clean week since this; a gate pause restarts it.
    #[serde(default)]
    pub warmup_start: u64,
    /// The `personal` stream's own warm-up clock, so neither its trouble nor the app's slows the
    /// other: from its first message, and again from a pause by its gate. Read it with
    /// [`Self::warmup_for`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_warmup_start: Option<u64>,
    /// Admin pause of the whole project (every stream).
    #[serde(default)]
    pub paused: Option<Pause>,
    /// Per-stream pauses (the gate's, or an admin's `--stream`).
    #[serde(default)]
    pub stream_paused: BTreeMap<Stream, Pause>,
    /// Whether the project holds mail approval ([`super::MailApproval`]) for this row's tenant.
    /// Never stored: [`Store::outbound_bound_in`], the only way a gate reads this row, derives it
    /// in the same transaction, so every check of [`Self::approved`] sees a revoke at once.
    #[serde(skip)]
    pub mail_approved: bool,
}

impl MailOutbound {
    /// Outbound is in effect: approved for outbound (D11) AND for mail (MB2). A revoked mail
    /// approval leaves `state` as it was, so approving mail again restores outbound as it stood.
    pub fn approved(&self) -> bool {
        self.state == OutboundState::Approved && self.mail_approved
    }

    /// The pause that stops `stream`, if any (the project's own pause first).
    pub fn pause_for(&self, stream: Stream) -> Option<&Pause> {
        self.paused
            .as_ref()
            .or_else(|| self.stream_paused.get(&stream))
    }

    /// When `stream`'s warm-up began. `personal` hasn't begun before its first message: whatever
    /// the time, that is its first week.
    pub fn warmup_for(&self, stream: Stream) -> u64 {
        match stream {
            Stream::Transactional | Stream::Marketing => self.warmup_start,
            Stream::Personal => self.personal_warmup_start.unwrap_or(u64::MAX),
        }
    }

    /// Start `stream`'s warm-up again: its gate paused it, or that pause was lifted.
    pub(super) fn restart_warmup(&mut self, stream: Stream, now: u64) {
        match stream {
            Stream::Transactional | Stream::Marketing => self.warmup_start = now,
            Stream::Personal => self.personal_warmup_start = Some(now),
        }
    }

    /// Provider tenant and configuration-set name for a stream. Fixed shape, `[a-z0-9-]`, 23
    /// characters: inside SES's 64-character tenant-name limit whatever the project's slug.
    pub fn provider_tenant(&self, stream: Stream) -> String {
        provider_tenant_name(&self.mail_id, stream)
    }
}

/// See [`MailOutbound::provider_tenant`]; teardown names tenants from the provisioned row alone.
pub fn provider_tenant_name(mail_id: &str, stream: Stream) -> String {
    format!("prj-{mail_id}-{}", stream.suffix())
}

/// The platform-wide kill switch (§4(f)).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GlobalOutbound {
    #[serde(default)]
    pub paused: Option<Pause>,
}

/// What exists at the provider for one `mail_id`. The provisioner makes the provider match the
/// approved state and records each step here, so removal knows what to delete even after the
/// project row is gone.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MailProvisioned {
    pub mail_id: String,
    pub project_id: String,
    /// Streams whose provider tenant + configuration set exist (and are associated).
    #[serde(default)]
    pub streams: Vec<Stream>,
    /// Registered identities: domain → the `dom_id` and the selector the provider signs with.
    #[serde(default)]
    pub identities: BTreeMap<String, ProvisionedIdentity>,
    /// The paused state the provider confirmed last, per stream: off the record from before a change
    /// is asked for until it's answered. An entry without its stream is a tenant being deleted.
    #[serde(default)]
    pub provider_paused: BTreeMap<Stream, bool>,
    /// When the provider last confirmed that it takes the stream's mail (again), or took
    /// [`Self::confirm_identity`] into its tenant: a refusal soon after may pass
    /// ([`super::SETTLING_SECS`]). Lost when an older build rewrites the row: refusals are final then.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub changed: BTreeMap<Stream, u64>,
    /// jkbase's confirmation identity (`unsub.{suffix}`) associated with this project's marketing
    /// tenant, so re-subscribe confirmations can go out on it (§4(l)).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_identity: Option<String>,
    /// The `personal` stream, from before its tenant is asked for, so a teardown takes a half-made
    /// one along. A build that doesn't know the field drops it when it rewrites the row: letters
    /// then wait until a later build has asked the provider again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal: Option<PersonalProvisioned>,
}

/// What the `personal` stream needs beyond [`MailProvisioned::streams`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersonalProvisioned {
    /// The identities associated with its tenant, by domain.
    #[serde(default)]
    pub identities: BTreeMap<String, PersonalIdentity>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersonalIdentity {
    pub dom_id: String,
    /// The public key the provider had verified when last asked. `None` = it hasn't yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_spki_b64: Option<String>,
    #[serde(default)]
    pub checked_unix: u64,
}

impl MailProvisioned {
    /// Whether the provider is known to take `stream`'s mail. A pause ends there some time after it
    /// ends here, and until then the provider refuses for good, so mail waits for this. Unknown = no.
    pub fn takes(&self, stream: Stream) -> bool {
        self.streams.contains(&stream) && self.provider_paused.get(&stream) == Some(&false)
    }

    /// Whether the provider takes a letter from `domain`: its identity is in the `personal` tenant
    /// and verified with the key it signs with now. Before that the provider refuses for good what
    /// it would take minutes later, so until then letters wait.
    pub fn personal_ready(&self, domain: &str) -> bool {
        let personal = self
            .personal
            .as_ref()
            .and_then(|p| p.identities.get(domain));
        self.identities
            .get(domain)
            .zip(personal)
            .is_some_and(|(id, p)| {
                p.dom_id == id.dom_id && p.verified_spki_b64.as_ref() == Some(&id.public_spki_b64)
            })
    }

    /// The provider has `domain` verified, in every tenant of the row.
    pub fn set_personal_ready(&mut self, domain: &str, now: u64) {
        if let Some(id) = self.identities.get(domain) {
            let ready = PersonalIdentity {
                dom_id: id.dom_id.clone(),
                verified_spki_b64: Some(id.public_spki_b64.clone()),
                checked_unix: now,
            };
            let personal = self.personal.get_or_insert_default();
            personal.identities.insert(domain.to_string(), ready);
        }
    }

    /// `domain`'s identity is about to leave the row's tenants: nothing counts on it any more, yet it
    /// stays on record to be removed, or made again. `true` if that is new.
    pub fn let_go(&mut self, domain: &str) -> bool {
        let app = match self.identities.get_mut(domain) {
            Some(id) => !std::mem::take(&mut id.dom_id).is_empty(),
            None => false,
        };
        self.forget_personal(domain) || app
    }

    /// `domain`'s identity is gone at the provider, and its place in every tenant with it.
    pub fn forget_identity(&mut self, domain: &str) {
        self.identities.remove(domain);
        self.forget_personal(domain);
    }

    /// `domain` is leaving the `personal` tenant. `true` if it was in it.
    pub fn forget_personal(&mut self, domain: &str) -> bool {
        let personal = self.personal.as_mut();
        personal.is_some_and(|p| p.identities.remove(domain).is_some())
    }

    /// Every stream whose tenant may exist, a half-made `personal` one and half-deleted ones
    /// included.
    pub fn streams_to_remove(&self) -> Vec<Stream> {
        let mut streams = self.streams.clone();
        let half = self.provider_paused.keys().copied();
        for s in half.chain(self.personal.as_ref().map(|_| Stream::Personal)) {
            if !streams.contains(&s) {
                streams.push(s);
            }
        }
        streams
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvisionedIdentity {
    /// Empty = on its way out ([`MailProvisioned::let_go`]).
    pub dom_id: String,
    pub selector: crate::mail::dkim::Selector,
    /// Public key of the key the provider signs with: a rotation switches it before promotion.
    pub public_spki_b64: String,
    /// When it was made, or last given another key. `None` = before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_unix: Option<u64>,
}

/// Outcome of [`Store::request_mail_outbound`] / [`Store::approve_mail_outbound`].
#[derive(Debug, PartialEq, Eq)]
pub enum OutboundWrite {
    Done,
    /// No such project, or not the caller's.
    ProjectGone,
    /// Approve: there's no request to approve (an admin approves what a tenant asked for).
    NotRequested,
    /// Approve: the project isn't approved for mail (MB2); that comes first.
    MailNotApproved,
    Unchanged,
}

fn decode<T: serde::de::DeserializeOwned>(v: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(v)?)
}

const GLOBAL_KEY: &str = "outbound";
/// Longest request note kept (a short "what we'd use it for").
pub const MAX_REQUEST_NOTE: usize = 500;

impl Store {
    pub fn get_mail_outbound(&self, project_id: &str) -> Result<Option<MailOutbound>> {
        let txn = self.db.begin_read()?;
        Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            project_id,
        )
    }

    /// The outbound row, only while its project is still its tenant's, with
    /// [`MailOutbound::mail_approved`] filled in (both re-derived on every read).
    pub(super) fn outbound_bound_in(
        outbound: &impl ReadableTable<&'static str, &'static [u8]>,
        projects: &impl ReadableTable<&'static str, &'static [u8]>,
        approvals: &impl ReadableTable<&'static str, &'static [u8]>,
        project_id: &str,
    ) -> Result<Option<MailOutbound>> {
        let Some(row) = outbound.get(project_id)? else {
            return Ok(None);
        };
        let mut o: MailOutbound = decode(row.value())?;
        let Some(p) = projects.get(project_id)? else {
            return Ok(None);
        };
        let p: Project = decode(p.value())?;
        if p.tenant_id.as_deref() != Some(o.tenant_id.as_str()) {
            return Ok(None);
        }
        o.mail_approved = Self::mail_approved_in(approvals, projects, project_id, &o.tenant_id)?;
        Ok(Some(o))
    }

    /// Record a tenant's request. Idempotent; an approved project stays approved (the note is
    /// updated). A stale row from a former owner of the slug is replaced, with a fresh `mail_id`.
    pub fn request_mail_outbound(
        &self,
        project_id: &str,
        tenant_id: &str,
        note: &str,
        now: u64,
    ) -> Result<OutboundWrite> {
        let note: String = note
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_REQUEST_NOTE)
            .collect();
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(OutboundWrite::ProjectGone);
        }
        let current = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            project_id,
        )?;
        let row = match current {
            Some(mut o) => {
                o.request_note = note;
                o
            }
            None => MailOutbound {
                project_id: project_id.to_string(),
                tenant_id: tenant_id.to_string(),
                mail_id: auth::generate_mail_outbound_id(),
                state: OutboundState::Requested,
                request_note: note,
                requested_unix: now,
                approved_unix: None,
                warmup_start: now,
                personal_warmup_start: None,
                paused: None,
                stream_paused: BTreeMap::new(),
                mail_approved: false,
            },
        };
        txn.open_table(MAIL_OUTBOUND)?
            .insert(project_id, serde_json::to_vec(&row)?.as_slice())?;
        txn.commit()?;
        Ok(OutboundWrite::Done)
    }

    /// Admin: approve a requested project (D11). Starts the warm-up clock. Only a mail-approved
    /// project (MB2) can be approved for outbound, decided in the same transaction as the write.
    pub fn approve_mail_outbound(&self, project_id: &str, now: u64) -> Result<OutboundWrite> {
        self.update_outbound(project_id, |o| {
            if !o.mail_approved {
                return Ok(OutboundWrite::MailNotApproved);
            }
            if o.approved() {
                return Ok(OutboundWrite::Unchanged);
            }
            if o.state != OutboundState::Requested {
                return Ok(OutboundWrite::NotRequested);
            }
            o.state = OutboundState::Approved;
            o.approved_unix = Some(now);
            o.warmup_start = now;
            Ok(OutboundWrite::Done)
        })
    }

    /// Admin: pause the project (`stream = None`) or one stream.
    pub fn pause_mail_outbound(
        &self,
        project_id: &str,
        stream: Option<Stream>,
        note: &str,
        now: u64,
    ) -> Result<OutboundWrite> {
        let pause = Pause {
            cause: PauseCause::Admin,
            at: now,
            note: note.chars().take(200).collect(),
        };
        self.update_outbound(project_id, |o| {
            match stream {
                None => o.paused = Some(pause),
                Some(s) => {
                    o.stream_paused.insert(s, pause);
                }
            }
            Ok(OutboundWrite::Done)
        })
    }

    /// Admin: lift the project pause (`None`: the project pause AND every stream pause) or one
    /// stream's pause. Lifting a gate pause restarts the warm-up clock (the cap drops back to the
    /// default and climbs again only while clean).
    pub fn unpause_mail_outbound(
        &self,
        project_id: &str,
        stream: Option<Stream>,
        now: u64,
    ) -> Result<OutboundWrite> {
        self.update_outbound(project_id, |o| {
            let project = match stream {
                None => o.paused.take(),
                Some(_) => None,
            };
            let lifted: BTreeMap<Stream, Pause> = match stream {
                None => std::mem::take(&mut o.stream_paused),
                Some(s) => o
                    .stream_paused
                    .remove(&s)
                    .map(|p| (s, p))
                    .into_iter()
                    .collect(),
            };
            if project.is_none() && lifted.is_empty() {
                return Ok(OutboundWrite::Unchanged);
            }
            for (s, p) in lifted {
                if p.cause != PauseCause::Admin {
                    o.restart_warmup(s, now);
                }
            }
            Ok(OutboundWrite::Done)
        })
    }

    fn update_outbound(
        &self,
        project_id: &str,
        f: impl FnOnce(&mut MailOutbound) -> Result<OutboundWrite>,
    ) -> Result<OutboundWrite> {
        let txn = self.db.begin_write()?;
        let current = Self::outbound_bound_in(
            &txn.open_table(MAIL_OUTBOUND)?,
            &txn.open_table(PROJECTS)?,
            &txn.open_table(MAIL_APPROVALS)?,
            project_id,
        )?;
        let Some(mut o) = current else {
            return Ok(OutboundWrite::ProjectGone);
        };
        let out = f(&mut o)?;
        if out == OutboundWrite::Done {
            txn.open_table(MAIL_OUTBOUND)?
                .insert(project_id, serde_json::to_vec(&o)?.as_slice())?;
            txn.commit()?;
        }
        Ok(out)
    }

    /// Every still-bound outbound row, requested or approved (the admin's queue and overview).
    pub fn list_mail_outbound(&self) -> Result<Vec<MailOutbound>> {
        let txn = self.db.begin_read()?;
        let outbound = txn.open_table(MAIL_OUTBOUND)?;
        let projects = txn.open_table(PROJECTS)?;
        let approvals = txn.open_table(MAIL_APPROVALS)?;
        let mut out = Vec::new();
        for entry in outbound.iter()? {
            let (k, _) = entry?;
            if let Some(o) = Self::outbound_bound_in(&outbound, &projects, &approvals, k.value())? {
                out.push(o);
            }
        }
        Ok(out)
    }

    /// Every approved, still-bound outbound row (the provisioner's desired set).
    pub fn list_approved_mail_outbound(&self) -> Result<Vec<MailOutbound>> {
        let txn = self.db.begin_read()?;
        let outbound = txn.open_table(MAIL_OUTBOUND)?;
        let projects = txn.open_table(PROJECTS)?;
        let approvals = txn.open_table(MAIL_APPROVALS)?;
        let mut out = Vec::new();
        for entry in outbound.iter()? {
            let (k, _) = entry?;
            if let Some(o) = Self::outbound_bound_in(&outbound, &projects, &approvals, k.value())?
                && o.approved()
            {
                out.push(o);
            }
        }
        Ok(out)
    }

    /// Whether `project_id`'s outbound is in effect now: approved for outbound and for mail.
    pub fn mail_outbound_approved(&self, project_id: &str) -> Result<bool> {
        Ok(self
            .get_mail_outbound(project_id)?
            .is_some_and(|o| o.approved()))
    }

    pub fn get_global_mail_outbound(&self) -> Result<GlobalOutbound> {
        let txn = self.db.begin_read()?;
        match txn.open_table(MAIL_GLOBAL)?.get(GLOBAL_KEY)? {
            Some(v) => decode(v.value()),
            None => Ok(GlobalOutbound::default()),
        }
    }

    /// Admin: the platform-wide kill switch.
    pub fn set_global_mail_pause(&self, paused: bool, note: &str, now: u64) -> Result<()> {
        let g = GlobalOutbound {
            paused: paused.then(|| Pause {
                cause: PauseCause::Admin,
                at: now,
                note: note.chars().take(200).collect(),
            }),
        };
        let txn = self.db.begin_write()?;
        txn.open_table(MAIL_GLOBAL)?
            .insert(GLOBAL_KEY, serde_json::to_vec(&g)?.as_slice())?;
        txn.commit()?;
        Ok(())
    }

    /// Teardown: drop the project's outbound row, sends, suppression list, `personal` bounces and
    /// marketing state (unsubscribes, re-subscribe queue, events). Gate counters age
    /// out; the provisioned row stays until the provisioner has removed the provider resources.
    pub fn delete_mail_outbound(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let removed: Option<MailOutbound> =
            match txn.open_table(MAIL_OUTBOUND)?.remove(project_id)? {
                Some(v) => Some(decode(v.value())?),
                None => None,
            };
        if let Some(o) = &removed {
            Self::drop_suppressions_in(&txn, &o.mail_id)?;
            Self::drop_personal_bounces_in(&txn, &o.mail_id)?;
            Self::drop_marketing_in(&txn, &o.mail_id)?;
        }
        Self::drop_sends_for_project_in(&txn, project_id)?;
        txn.commit()?;
        Ok(removed.is_some())
    }

    // -- Provisioned state --

    pub fn get_mail_provisioned(&self, mail_id: &str) -> Result<Option<MailProvisioned>> {
        let txn = self.db.begin_read()?;
        match txn.open_table(MAIL_PROVISIONED)?.get(mail_id)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    pub fn list_mail_provisioned(&self) -> Result<Vec<MailProvisioned>> {
        let txn = self.db.begin_read()?;
        let mut out = Vec::new();
        for entry in txn.open_table(MAIL_PROVISIONED)?.iter()? {
            out.push(decode(entry?.1.value())?);
        }
        Ok(out)
    }

    pub fn put_mail_provisioned(&self, p: &MailProvisioned) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(MAIL_PROVISIONED)?
            .insert(p.mail_id.as_str(), serde_json::to_vec(p)?.as_slice())?;
        txn.commit()?;
        Ok(())
    }

    /// The public key the provider signs `dom_id`'s domain with, if an identity for it is
    /// provisioned. The DNS reconciler promotes a pending key only once this is that key.
    pub fn provider_signing_key(&self, dom_id: &str) -> Result<Option<String>> {
        Ok(self
            .list_mail_provisioned()?
            .into_iter()
            .flat_map(|p| p.identities.into_values())
            .find(|i| i.dom_id == dom_id)
            .map(|i| i.public_spki_b64))
    }

    pub fn delete_mail_provisioned(&self, mail_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(MAIL_PROVISIONED)?.remove(mail_id)?;
        txn.commit()?;
        Ok(())
    }
}

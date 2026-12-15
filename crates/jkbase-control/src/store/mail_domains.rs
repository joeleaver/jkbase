//! Managed mail (M1): mail domains and their DKIM key state (docs/managed-mail-design.md §4(c)).
//!
//! A mail domain is a mail enablement on a custom domain the project has already verified. Its
//! validity is never cached: every read that matters ([`Store::mail_domain_binding_valid`], the
//! publishable set the DNS reconciler uses, M2's From check) re-derives it from the `DOMAINS` row —
//! still `Custom`, still `Active`, still this project's and tenant's — and from the project's
//! current owner. So a domain removed, taken over by proof, or orphaned by a project delete stops
//! being a mail domain at once, even before the row is garbage-collected.

use super::*;
use crate::mail::dkim::{DkimKey, Selector};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailDomainStatus {
    /// Added; the tenant hasn't published (or we haven't yet seen) the DKIM + bounce CNAMEs.
    Pending,
    /// The tenant's CNAMEs into our zone resolved at verify time; a DKIM key exists and our records
    /// are published.
    Verified,
    /// Written by a newer binary: kept, never published, never sends.
    #[serde(other)]
    Unknown,
}

/// A mail domain. Keyed globally by `domain` (one owner at a time, like the custom domain it rides
/// on). `dom_id` names its records in our zone and is never reused, so a re-add — by anyone — gets
/// fresh names, and a stale tenant CNAME can never point at someone else's key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MailDomain {
    pub domain: String,
    pub dom_id: String,
    pub project_id: String,
    pub tenant_id: String,
    pub status: MailDomainStatus,
    pub created_unix: u64,
    #[serde(default)]
    pub verified_unix: Option<u64>,
}

/// A key published at its selector but not yet signing. `visible_since` is when the reconciler
/// first saw it at a public resolver; promotion waits a negative-cache TTL past THAT (not past the
/// mint), because a resolver that asked before the record existed may hold an NXDOMAIN until then.
#[derive(Clone, Serialize, Deserialize)]
pub struct PendingDkim {
    pub key: DkimKey,
    #[serde(default)]
    pub visible_since: Option<u64>,
}

/// A rotated-out key still answering at its selector so in-flight signatures verify. Only the
/// public half is kept: a retiring key can be looked up, never sign.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetiringDkim {
    pub selector: Selector,
    pub public_spki_b64: String,
    pub retire_at: u64,
}

/// A mail domain's DKIM keys, keyed by `dom_id` (so a takeover's fresh id can never inherit a key).
/// Not `Debug`: it holds private keys (P0-MAIL-8).
#[derive(Clone, Serialize, Deserialize)]
pub struct DkimState {
    pub dom_id: String,
    /// The signing key. Its selector is what the delivery backend signs with.
    pub active: DkimKey,
    pub pending: Option<PendingDkim>,
    pub retiring: Option<RetiringDkim>,
}

impl DkimState {
    /// Every selector with a key that must be answering in DNS now, with its public key.
    pub fn published(&self) -> Vec<(Selector, &str)> {
        let mut out = vec![(self.active.selector, self.active.public_spki_b64.as_str())];
        if let Some(p) = &self.pending {
            out.push((p.key.selector, p.key.public_spki_b64.as_str()));
        }
        if let Some(r) = &self.retiring {
            out.push((r.selector, r.public_spki_b64.as_str()));
        }
        out
    }
}

/// Outcome of [`Store::add_mail_domain`].
#[derive(Debug)]
pub enum MailDomainAdd {
    Added(MailDomain),
    /// Already a mail domain of this project; unchanged.
    AlreadyAdded(MailDomain),
    /// Not an Active custom domain of this project (and tenant).
    NotEligible,
    /// The project is gone or no longer the caller's.
    ProjectGone,
    LimitReached(String),
}

/// Outcome of the conditional writes ([`Store::verify_mail_domain`], [`Store::start_dkim_rotation`]).
#[derive(Debug, PartialEq, Eq)]
pub enum MailDomainWrite {
    Done,
    /// No such mail domain for this project, or its custom-domain binding no longer holds.
    NotFound,
    /// The row or key state changed since the caller read it; nothing written.
    Stale,
    /// A rotation is already in progress (a key pending or retiring).
    Busy,
}

/// A verified, still-bound mail domain and its DKIM state: one entry of the publishable set.
pub struct PublishableMailDomain {
    pub domain: MailDomain,
    pub dkim: Option<DkimState>,
}

fn decode<T: serde::de::DeserializeOwned>(v: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(v)?)
}

/// The binding check over already-open tables (works in read and write txns alike).
pub(super) fn binding_valid_in(
    domains: &impl ReadableTable<&'static str, &'static [u8]>,
    projects: &impl ReadableTable<&'static str, &'static [u8]>,
    md: &MailDomain,
) -> Result<bool> {
    Ok(binding_in(domains, projects, md)? == Binding::Bound)
}

/// Whether a mail domain's binding holds. `Indeterminate` = a row written by a newer binary (an
/// unknown domain kind or status): it is neither published nor garbage-collected, so a rollback
/// never destroys keys (and forces new tenant CNAMEs) over a status this binary can't read.
#[derive(Debug, PartialEq, Eq)]
enum Binding {
    Bound,
    Unbound,
    Indeterminate,
}

fn binding_in(
    domains: &impl ReadableTable<&'static str, &'static [u8]>,
    projects: &impl ReadableTable<&'static str, &'static [u8]>,
    md: &MailDomain,
) -> Result<Binding> {
    let Some(row) = domains.get(md.domain.as_str())? else {
        return Ok(Binding::Unbound);
    };
    let row: DomainRecord = decode(row.value())?;
    if row.project_id != md.project_id || row.tenant_id != md.tenant_id {
        return Ok(Binding::Unbound);
    }
    if row.kind == DomainKind::Unknown || row.status == DomainStatus::Unknown {
        return Ok(Binding::Indeterminate);
    }
    if row.kind != DomainKind::Custom || row.status != DomainStatus::Active {
        return Ok(Binding::Unbound);
    }
    let Some(p) = projects.get(md.project_id.as_str())? else {
        return Ok(Binding::Unbound);
    };
    let p: Project = decode(p.value())?;
    Ok(if p.tenant_id.as_deref() == Some(md.tenant_id.as_str()) {
        Binding::Bound
    } else {
        Binding::Unbound
    })
}

impl Store {
    /// Mail domains per project. Each costs four records in a zone shared with the platform's own.
    pub const MAX_MAIL_DOMAINS_PER_PROJECT: usize = 5;
    /// Mail domains per tenant (across projects), so a tenant can't multiply the project cap.
    pub const MAX_MAIL_DOMAINS_PER_TENANT: usize = 10;
    /// Platform-wide ceiling: a backstop for the DNS zone's record quota (4 records each), so no
    /// number of free accounts can exhaust the zone the platform's own records live in.
    pub const MAX_MAIL_DOMAINS_TOTAL: usize = 1000;
    /// How long a rotated-out DKIM key keeps answering (design §4(c): a week).
    pub const DKIM_RETIRE_GRACE_SECS: u64 = 7 * 24 * 3600;
    /// How long after a new key is first visible at a public resolver before it may sign. Must be
    /// at least the zone's negative-cache TTL (RFC 2308: min(SOA TTL, SOA MINIMUM)); both
    /// candidate zones (`jkbase.app`, `jkhost.app`) have MINIMUM 1800 s on 2026-12-14. Twice that.
    pub const DKIM_PROMOTE_AFTER_VISIBLE_SECS: u64 = 3600;

    fn mail_domain_count_for_project(
        index: &impl ReadableTable<&'static str, &'static [u8]>,
        project_id: &str,
    ) -> Result<usize> {
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        Ok(index.range(lo.as_str()..hi.as_str())?.count())
    }

    /// Remove a mail domain row, its index entry and its DKIM state inside `txn`.
    fn drop_mail_domain_in(txn: &redb::WriteTransaction, md: &MailDomain) -> Result<()> {
        txn.open_table(MAIL_DOMAINS)?.remove(md.domain.as_str())?;
        let index_key = format!("{}:{}", md.project_id, md.domain);
        txn.open_table(MAIL_DOMAINS_BY_PROJECT)?.remove(index_key.as_str())?;
        txn.open_table(MAIL_DKIM_KEYS)?.remove(md.dom_id.as_str())?;
        Ok(())
    }

    /// Enable mail on `domain` for `project_id`. Everything is decided in one write txn: the
    /// project is still `tenant_id`'s, `domain` is an Active Custom domain of that project, and the
    /// caps hold. An existing row for another project is necessarily stale (the custom domain is
    /// globally unique and now ours) and is replaced, keys and all, under a fresh `dom_id`.
    pub fn add_mail_domain(
        &self,
        domain: &str,
        project_id: &str,
        tenant_id: &str,
        now: u64,
    ) -> Result<MailDomainAdd> {
        let candidate = MailDomain {
            domain: domain.to_string(),
            dom_id: auth::generate_mail_dom_id(),
            project_id: project_id.to_string(),
            tenant_id: tenant_id.to_string(),
            status: MailDomainStatus::Pending,
            created_unix: now,
            verified_unix: None,
        };
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(MailDomainAdd::ProjectGone);
        }
        let (bound, existing) = {
            let domains = txn.open_table(DOMAINS)?;
            let projects = txn.open_table(PROJECTS)?;
            let mail = txn.open_table(MAIL_DOMAINS)?;
            let existing: Option<MailDomain> = match mail.get(domain)? {
                Some(v) => Some(decode(v.value())?),
                None => None,
            };
            (binding_valid_in(&domains, &projects, &candidate)?, existing)
        };
        if !bound {
            return Ok(MailDomainAdd::NotEligible);
        }
        if let Some(md) = existing {
            if md.project_id == project_id && md.tenant_id == tenant_id {
                return Ok(MailDomainAdd::AlreadyAdded(md));
            }
            // Stale: the custom domain now belongs to us, so that row's binding is broken.
            Self::drop_mail_domain_in(&txn, &md)?;
        }
        {
            let index = txn.open_table(MAIL_DOMAINS_BY_PROJECT)?;
            if Self::mail_domain_count_for_project(&index, project_id)?
                >= Self::MAX_MAIL_DOMAINS_PER_PROJECT
            {
                return Ok(MailDomainAdd::LimitReached(format!(
                    "mail domain limit reached ({} per project)",
                    Self::MAX_MAIL_DOMAINS_PER_PROJECT
                )));
            }
            let mail = txn.open_table(MAIL_DOMAINS)?;
            let (mut total, mut for_tenant) = (0usize, 0usize);
            for entry in mail.iter()? {
                let (_k, v) = entry?;
                total += 1;
                if decode::<MailDomain>(v.value())?.tenant_id == tenant_id {
                    for_tenant += 1;
                }
            }
            if for_tenant >= Self::MAX_MAIL_DOMAINS_PER_TENANT {
                return Ok(MailDomainAdd::LimitReached(format!(
                    "mail domain limit reached ({} per account)",
                    Self::MAX_MAIL_DOMAINS_PER_TENANT
                )));
            }
            if total >= Self::MAX_MAIL_DOMAINS_TOTAL {
                return Ok(MailDomainAdd::LimitReached(
                    "the platform's mail domain capacity is full; contact support".into(),
                ));
            }
        }
        {
            let mut mail = txn.open_table(MAIL_DOMAINS)?;
            mail.insert(domain, serde_json::to_vec(&candidate)?.as_slice())?;
            let index_key = format!("{project_id}:{domain}");
            txn.open_table(MAIL_DOMAINS_BY_PROJECT)?
                .insert(index_key.as_str(), domain.as_bytes())?;
        }
        txn.commit()?;
        Ok(MailDomainAdd::Added(candidate))
    }

    pub fn get_mail_domain(&self, domain: &str) -> Result<Option<MailDomain>> {
        let txn = self.db.begin_read()?;
        match txn.open_table(MAIL_DOMAINS)?.get(domain)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    /// `domain` as a mail domain of `project_id` — `None` if it isn't one (another project's row is
    /// indistinguishable from no row, so ids can't be probed across tenants).
    pub fn get_project_mail_domain(&self, project_id: &str, domain: &str) -> Result<Option<MailDomain>> {
        Ok(self
            .get_mail_domain(domain)?
            .filter(|md| md.project_id == project_id))
    }

    /// Whether `md` still rides on an Active custom domain of its project, owned by its tenant.
    pub fn mail_domain_binding_valid(&self, md: &MailDomain) -> Result<bool> {
        let txn = self.db.begin_read()?;
        binding_valid_in(&txn.open_table(DOMAINS)?, &txn.open_table(PROJECTS)?, md)
    }

    pub fn list_mail_domains(&self, project_id: &str) -> Result<Vec<MailDomain>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(MAIL_DOMAINS_BY_PROJECT)?;
        let mail = txn.open_table(MAIL_DOMAINS)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for entry in index.range(lo.as_str()..hi.as_str())? {
            let (_k, v) = entry?;
            let domain = String::from_utf8_lossy(v.value()).into_owned();
            if let Some(row) = mail.get(domain.as_str())? {
                let md: MailDomain = decode(row.value())?;
                if md.project_id == project_id {
                    out.push(md);
                }
            }
        }
        out.sort_by(|a, b| a.domain.cmp(&b.domain));
        Ok(out)
    }

    pub fn get_dkim_state(&self, dom_id: &str) -> Result<Option<DkimState>> {
        let txn = self.db.begin_read()?;
        match txn.open_table(MAIL_DKIM_KEYS)?.get(dom_id)? {
            Some(v) => Ok(Some(decode(v.value())?)),
            None => Ok(None),
        }
    }

    /// Mark `expected` verified and install `key` as its first DKIM key — only if the row is still
    /// exactly `expected` (same `dom_id`, still Pending) and still bound. The key is generated by the
    /// caller outside the txn (RSA keygen is slow), so this is the re-check under the write lock.
    pub fn verify_mail_domain(&self, expected: &MailDomain, key: DkimKey, now: u64) -> Result<MailDomainWrite> {
        let txn = self.db.begin_write()?;
        let current: Option<MailDomain> = match txn.open_table(MAIL_DOMAINS)?.get(expected.domain.as_str())? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        let Some(mut md) = current.filter(|m| m.project_id == expected.project_id) else {
            return Ok(MailDomainWrite::NotFound);
        };
        if md.dom_id != expected.dom_id || md.status != MailDomainStatus::Pending {
            return Ok(MailDomainWrite::Stale);
        }
        if !binding_valid_in(&txn.open_table(DOMAINS)?, &txn.open_table(PROJECTS)?, &md)? {
            return Ok(MailDomainWrite::NotFound);
        }
        md.status = MailDomainStatus::Verified;
        md.verified_unix = Some(now);
        txn.open_table(MAIL_DOMAINS)?
            .insert(md.domain.as_str(), serde_json::to_vec(&md)?.as_slice())?;
        {
            let mut keys = txn.open_table(MAIL_DKIM_KEYS)?;
            if keys.get(md.dom_id.as_str())?.is_none() {
                let state = DkimState {
                    dom_id: md.dom_id.clone(),
                    active: key,
                    pending: None,
                    retiring: None,
                };
                keys.insert(md.dom_id.as_str(), serde_json::to_vec(&state)?.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(MailDomainWrite::Done)
    }

    /// Begin a rotation: publish `key` at the selector the active key isn't using. Refused while a
    /// rotation is in progress (a key pending, or the other selector still retiring), which also
    /// bounds rotation churn to one per grace week. `key.selector` must be that other selector.
    pub fn start_dkim_rotation(&self, project_id: &str, domain: &str, key: DkimKey) -> Result<MailDomainWrite> {
        let txn = self.db.begin_write()?;
        let md: Option<MailDomain> = match txn.open_table(MAIL_DOMAINS)?.get(domain)? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        let Some(md) = md.filter(|m| m.project_id == project_id) else {
            return Ok(MailDomainWrite::NotFound);
        };
        if md.status != MailDomainStatus::Verified
            || !binding_valid_in(&txn.open_table(DOMAINS)?, &txn.open_table(PROJECTS)?, &md)?
        {
            return Ok(MailDomainWrite::NotFound);
        }
        {
            let mut keys = txn.open_table(MAIL_DKIM_KEYS)?;
            let state: Option<DkimState> = match keys.get(md.dom_id.as_str())? {
                Some(v) => Some(decode(v.value())?),
                None => None,
            };
            let Some(mut state) = state else {
                return Ok(MailDomainWrite::NotFound);
            };
            if state.pending.is_some() || state.retiring.is_some() {
                return Ok(MailDomainWrite::Busy);
            }
            if key.selector != state.active.selector.other() {
                return Ok(MailDomainWrite::Stale);
            }
            state.pending = Some(PendingDkim {
                key,
                visible_since: None,
            });
            keys.insert(md.dom_id.as_str(), serde_json::to_vec(&state)?.as_slice())?;
        }
        txn.commit()?;
        Ok(MailDomainWrite::Done)
    }

    /// Record that `dom_id`'s pending key (identified by its public key, so a newer pending key is
    /// never credited with an older one's sighting) is visible at a public resolver. Idempotent:
    /// the first sighting sticks.
    pub fn mark_dkim_pending_visible(&self, dom_id: &str, public_spki_b64: &str, now: u64) -> Result<bool> {
        self.update_dkim_state(dom_id, |state| match &mut state.pending {
            Some(p) if p.key.public_spki_b64 == public_spki_b64 && p.visible_since.is_none() => {
                p.visible_since = Some(now);
                true
            }
            _ => false,
        })
    }

    /// Promote `dom_id`'s pending key to active once it has been visible for
    /// [`Self::DKIM_PROMOTE_AFTER_VISIBLE_SECS`]; the outgoing key keeps answering (public half
    /// only) for [`Self::DKIM_RETIRE_GRACE_SECS`]. M2: the delivery backend's signing selector is
    /// switched (SES `PutEmailIdentityDkimSigningAttributes`) BEFORE this commits, so the store never
    /// claims a selector the backend isn't using.
    pub fn promote_dkim_pending(&self, dom_id: &str, public_spki_b64: &str, now: u64) -> Result<bool> {
        self.update_dkim_state(dom_id, |state| {
            let ready = matches!(&state.pending, Some(p)
                if p.key.public_spki_b64 == public_spki_b64
                    && p.visible_since.is_some_and(|t| now >= t.saturating_add(Self::DKIM_PROMOTE_AFTER_VISIBLE_SECS)));
            if !ready || state.retiring.is_some() {
                return false;
            }
            let Some(pending) = state.pending.take() else {
                return false;
            };
            let outgoing = std::mem::replace(&mut state.active, pending.key);
            state.retiring = Some(RetiringDkim {
                selector: outgoing.selector,
                public_spki_b64: outgoing.public_spki_b64,
                retire_at: now.saturating_add(Self::DKIM_RETIRE_GRACE_SECS),
            });
            true
        })
    }

    /// Drop retiring keys whose grace week is over (their records then leave DNS). Returns how many.
    pub fn retire_expired_dkim(&self, now: u64) -> Result<usize> {
        let txn = self.db.begin_write()?;
        let mut n = 0;
        {
            let mut keys = txn.open_table(MAIL_DKIM_KEYS)?;
            let mut due = Vec::new();
            for entry in keys.iter()? {
                let (k, v) = entry?;
                let mut s: DkimState = decode(v.value())?;
                if s.retiring.as_ref().is_some_and(|r| now >= r.retire_at) {
                    s.retiring = None;
                    due.push((k.value().to_string(), s));
                }
            }
            for (k, s) in due {
                keys.insert(k.as_str(), serde_json::to_vec(&s)?.as_slice())?;
                n += 1;
            }
        }
        txn.commit()?;
        Ok(n)
    }

    fn update_dkim_state(&self, dom_id: &str, f: impl FnOnce(&mut DkimState) -> bool) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let changed = {
            let mut keys = txn.open_table(MAIL_DKIM_KEYS)?;
            let state: Option<DkimState> = match keys.get(dom_id)? {
                Some(v) => Some(decode(v.value())?),
                None => None,
            };
            match state {
                Some(mut s) => {
                    let changed = f(&mut s);
                    if changed {
                        keys.insert(dom_id, serde_json::to_vec(&s)?.as_slice())?;
                    }
                    changed
                }
                None => false,
            }
        };
        if changed {
            txn.commit()?;
        }
        Ok(changed)
    }

    /// Remove `domain` from `project_id`'s mail domains (keys and all). Returns whether it was one.
    pub fn remove_mail_domain(&self, project_id: &str, domain: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let md: Option<MailDomain> = match txn.open_table(MAIL_DOMAINS)?.get(domain)? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        let Some(md) = md.filter(|m| m.project_id == project_id) else {
            return Ok(false);
        };
        Self::drop_mail_domain_in(&txn, &md)?;
        txn.commit()?;
        Ok(true)
    }

    /// Remove every mail domain of `project_id` (teardown). Returns how many.
    pub fn delete_all_mail_domains(&self, project_id: &str) -> Result<usize> {
        let mds = self.list_mail_domains(project_id)?;
        let txn = self.db.begin_write()?;
        for md in &mds {
            Self::drop_mail_domain_in(&txn, md)?;
        }
        // Index entries whose primary row is missing or another project's (never expected, but a
        // dangling entry would count against the cap forever).
        {
            let mut index = txn.open_table(MAIL_DOMAINS_BY_PROJECT)?;
            let lo = format!("{project_id}:");
            let hi = format!("{project_id};");
            let left: Vec<String> = index
                .range(lo.as_str()..hi.as_str())?
                .filter_map(|e| e.ok())
                .map(|(k, _)| k.value().to_string())
                .collect();
            for k in left {
                index.remove(k.as_str())?;
            }
        }
        txn.commit()?;
        Ok(mds.len())
    }

    /// Garbage-collect mail domains whose binding no longer holds (custom domain removed, taken
    /// over, project deleted or re-owned). Each is re-checked under the write lock before it goes.
    pub fn gc_unbound_mail_domains(&self) -> Result<Vec<MailDomain>> {
        let txn = self.db.begin_write()?;
        let mut dropped = Vec::new();
        {
            let all: Vec<MailDomain> = {
                let mail = txn.open_table(MAIL_DOMAINS)?;
                let mut v = Vec::new();
                for entry in mail.iter()? {
                    v.push(decode(entry?.1.value())?);
                }
                v
            };
            for md in all {
                let binding = binding_in(&txn.open_table(DOMAINS)?, &txn.open_table(PROJECTS)?, &md)?;
                if binding == Binding::Unbound {
                    Self::drop_mail_domain_in(&txn, &md)?;
                    dropped.push(md);
                }
            }
        }
        txn.commit()?;
        Ok(dropped)
    }

    /// Every mail domain whose records belong in DNS now: Verified, still bound, and its project
    /// approved for outbound (D11: nothing is published for a project an admin hasn't approved),
    /// with its DKIM state, read in one snapshot. The DNS reconciler's and the provisioner's
    /// desired sets are built from exactly this.
    pub fn list_publishable_mail_domains(&self) -> Result<Vec<PublishableMailDomain>> {
        let txn = self.db.begin_read()?;
        let mail = txn.open_table(MAIL_DOMAINS)?;
        let domains = txn.open_table(DOMAINS)?;
        let projects = txn.open_table(PROJECTS)?;
        let keys = txn.open_table(MAIL_DKIM_KEYS)?;
        let outbound = txn.open_table(MAIL_OUTBOUND)?;
        let mut out = Vec::new();
        for entry in mail.iter()? {
            let md: MailDomain = decode(entry?.1.value())?;
            if md.status != MailDomainStatus::Verified || !binding_valid_in(&domains, &projects, &md)? {
                continue;
            }
            let approved = Self::outbound_bound_in(&outbound, &projects, &md.project_id)?
                .is_some_and(|o| o.approved() && o.tenant_id == md.tenant_id);
            if !approved {
                continue;
            }
            let dkim = match keys.get(md.dom_id.as_str())? {
                Some(v) => Some(decode(v.value())?),
                None => None,
            };
            out.push(PublishableMailDomain { domain: md, dkim });
        }
        Ok(out)
    }
}

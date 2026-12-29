//! Custom domains: records, the host-keyed tables, reservation, and per-project
//! listing / purge.

use super::*;

/// Subdomain labels reserved for the platform; tenants cannot claim them as new
/// hostnames (existing projects with these ids are grandfathered at backfill). Managed mail
/// (docs/managed-mail-design.md) takes `m` (jkbase's DNS records live under `m.{domain}`; once one
/// exists, `m.{domain}` stops matching the `*.{domain}` wildcard, so a tenant there would go dark),
/// `mail` (the send API, M2) and `mx` (the inbound MX, M4).
///
/// The rest came with mail on the platform's own domain (docs/managed-mailboxes-design.md §8.6, §9).
/// Under `<platform>` a host name can speak for the addresses at `<platform>`: mail clients ask
/// `autoconfig` and `autodiscover` for the server to give the password to, `openpgpkey` answers
/// for the keys of its people and `mta-sts` for where its mail goes.
pub const RESERVED_LABELS: &[&str] = &[
    "api",
    "www",
    "console",
    "storage",
    "auth",
    "m",
    "mail",
    "mx",
    // Mail's own names.
    "autoconfig",
    "autodiscover",
    "bounce",
    "imap",
    "mta-sts",
    "openpgpkey",
    "pop",
    "pop3",
    "smtp",
    "source",
    "webmail",
    // Names people take for the platform itself.
    "abuse",
    "admin",
    "administrator",
    "billing",
    "hostmaster",
    "mailer-daemon",
    "no-reply",
    "noreply",
    "postmaster",
    "root",
    "security",
    "support",
    "webmaster",
    // The files addresses, `<project>.files.` and `<project>.signed.<platform>`
    // (docs/files-address.md).
    "files",
    "signed",
    CDN_ORIGIN_LABEL,
];

/// Where the CDN fetches the files addresses' files from: `cdn-origin.<platform>`
/// (docs/cdn-operations.md).
pub const CDN_ORIGIN_LABEL: &str = "cdn-origin";

/// Outcome of [`Store::claim_project_domain`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectDomainClaim {
    Claimed,
    /// The host is already claimed.
    Taken,
    /// The project no longer exists, or is no longer the claimant's.
    ProjectGone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DomainKind {
    /// `<label>.jkbase.app` — platform-owned, covered by the wildcard cert.
    Subdomain,
    /// An external domain (e.g. `docs.example.com`) the tenant must prove they own.
    Custom,
    /// `*.<base>` under an external domain: routes any ONE label under `<base>` to the
    /// project (exact hosts always win). Ownership is proven on `<base>` with the same
    /// DNS-TXT challenge as [`DomainKind::Custom`]; the cert is DNS-01 via CNAME
    /// delegation ([`DomainRecord::acme_delegation`]). Host key is the literal `*.<base>`.
    /// Stored in `WILDCARD_DOMAINS`, never in DOMAINS (rollback safety).
    Wildcard,
    /// The platform's own domain, held by the one project an operator let have mailboxes there
    /// ([`Store::grant_platform_mail_domain`], its only writer). It names the holder and nothing
    /// else: it never routes, is in no listing of domains and no project's cache of them.
    PlatformMail,
    /// A kind written by a NEWER binary. Decodes instead of failing (so a rollback can't
    /// empty the domain map); such rows keep their key reserved but never route.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DomainStatus {
    /// Claimed but not yet routable (custom domains await DNS-TXT verification).
    Pending,
    /// Verified/owned and eligible for routing.
    Active,
    /// A status written by a NEWER binary. Decodes instead of failing (so a rollback
    /// keeps the row), is never routed (only `Active` is), and is never overwritten by
    /// verification (which only flips `Pending`).
    #[serde(other)]
    Unknown,
}

/// A claimed hostname. The registry of these is the single source of truth for
/// routing — global uniqueness is enforced on `host` (the routing key: a bare
/// label for [`DomainKind::Subdomain`], the full host for [`DomainKind::Custom`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainRecord {
    pub host: String,
    pub project_id: String,
    pub tenant_id: String,
    /// Which site within the project this host serves; `None` = the default site.
    pub site: Option<String>,
    pub kind: DomainKind,
    pub status: DomainStatus,
    /// DNS-TXT verification token (relevant for custom + wildcard domains).
    pub token: String,
    pub created_at: u64,
    /// [`DomainKind::Wildcard`] only: random DNS label (128 bits, lowercase hex) the
    /// tenant's `_acme-challenge.<base>` must CNAME to under the platform's ACME
    /// delegation zone. Per-domain and minted server-side, so no tenant can steer where
    /// the platform publishes a DNS-01 answer, nor answer for another tenant's name.
    /// `#[serde(default)]` + skipped when `None`: pre-wildcard records load unchanged
    /// and exact records serialize byte-identically to before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acme_delegation: Option<String>,
}

impl DomainRecord {
    /// The proxy-side routing target for this (Active) record.
    pub fn target(&self) -> jkbase_common::routing::DomainTarget {
        jkbase_common::routing::DomainTarget {
            project_id: self.project_id.clone(),
            site: self.site.clone(),
            acme_delegation: self.acme_delegation.clone(),
        }
    }

    /// The name whose DNS proves ownership: the host itself, or `<base>` for a
    /// wildcard (`*.<base>`). The TXT challenge lives at `_jkbase-challenge.<this>`.
    pub fn ownership_name(&self) -> &str {
        self.host
            .strip_prefix(jkbase_common::routing::WILDCARD_PREFIX)
            .unwrap_or(&self.host)
    }
}

/// Result of [`Store::activate_claim`].
#[derive(Debug, PartialEq, Eq)]
pub enum Activation {
    Activated,
    /// Another tenant holds an overlapping name Active; nothing written.
    Conflict,
    /// The row changed (removed / replaced / already active) since it was read; nothing
    /// written.
    Stale,
    /// A proof-wins takeover would exceed the verifying tenant's wildcard cap.
    OverCap,
}

fn domain_table(host: &str) -> TableDefinition<'static, &'static str, &'static [u8]> {
    if is_wildcard_key(host) {
        WILDCARD_DOMAINS
    } else {
        DOMAINS
    }
}

/// A record's key and kind must agree on its table: wildcard ⇔ `*.` key. Every ordinary write
/// comes through here, so none of them can make a [`DomainKind::PlatformMail`] row.
pub(super) fn check_domain_table(r: &DomainRecord) -> Result<()> {
    anyhow::ensure!(
        r.kind != DomainKind::PlatformMail,
        "'{}' is not an ordinary domain",
        r.host
    );
    anyhow::ensure!(
        (r.kind == DomainKind::Wildcard) == is_wildcard_key(&r.host),
        "domain record kind/key mismatch for '{}'",
        r.host
    );
    Ok(())
}

/// Whether `host` is a reserved platform label.
pub fn host_is_reserved(host: &str) -> bool {
    RESERVED_LABELS.contains(&host)
}

impl Store {
    // -- Domains --

    pub fn get_domain(&self, host: &str) -> Result<Option<DomainRecord>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(domain_table(host))?;
        match table.get(host)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    /// Atomically claim a host: fails if it's already taken. The availability
    /// check and the insert happen in one write txn to avoid a TOCTOU race
    /// between two tenants claiming the same host.
    pub fn claim_domain(&self, record: &DomainRecord) -> Result<bool> {
        check_domain_table(record)?;
        let txn = self.db.begin_write()?;
        let claimed = {
            let mut table = txn.open_table(domain_table(&record.host))?;
            if table.get(record.host.as_str())?.is_some() {
                false
            } else {
                let data = serde_json::to_vec(record)?;
                table.insert(record.host.as_str(), data.as_slice())?;
                true
            }
        };
        txn.commit()?;
        Ok(claimed)
    }

    /// [`Self::claim_domain`] for a tenant attaching a host to an EXISTING project: the claim
    /// lands only if `record.project_id` is still a live project owned by `record.tenant_id`,
    /// checked in the same write txn. The caller's ownership check is otherwise a separate txn,
    /// and a delete (plus a re-registration of the slug by another tenant) committing between
    /// the two would leave the claim on a dead id — or on the next owner's project.
    pub fn claim_project_domain(&self, record: &DomainRecord) -> Result<ProjectDomainClaim> {
        check_domain_table(record)?;
        let txn = self.db.begin_write()?;
        let outcome = if !Self::project_owned_in(&txn, &record.project_id, &record.tenant_id)? {
            ProjectDomainClaim::ProjectGone
        } else {
            let mut table = txn.open_table(domain_table(&record.host))?;
            if table.get(record.host.as_str())?.is_some() {
                ProjectDomainClaim::Taken
            } else {
                let data = serde_json::to_vec(record)?;
                table.insert(record.host.as_str(), data.as_slice())?;
                ProjectDomainClaim::Claimed
            }
        };
        if outcome == ProjectDomainClaim::Claimed {
            txn.commit()?;
        }
        Ok(outcome)
    }

    /// Overwrite an existing record (e.g. flipping Pending → Active on verify).
    pub fn save_domain(&self, record: &DomainRecord) -> Result<()> {
        check_domain_table(record)?;
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(domain_table(&record.host))?;
            let data = serde_json::to_vec(record)?;
            table.insert(record.host.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Remove a host's claim. Releasing a VERIFIED wildcard also rotates its owner's
    /// claim-proof generation, in the same txn (see `CLAIM_GENERATIONS`).
    pub fn remove_domain(&self, host: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(domain_table(host))?;
            let removed = table.remove(host)?.map(|v| v.value().to_vec());
            if let Some(bytes) = &removed {
                let mut generations = txn.open_table(CLAIM_GENERATIONS)?;
                rotate_if_verified_wildcard(&mut generations, bytes)?;
            }
            removed.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    /// [`Self::remove_domain`], but only if the row is STILL `tenant_id`'s claim for
    /// `project_id` — decided inside the write txn. A caller's ownership check and its
    /// removal are otherwise two txns, and a proof-wins takeover committing between them
    /// would let the loser delete the winner's fresh Active row (dropping its cert and
    /// rotating its proof generation). `false` = nothing removed.
    pub fn remove_domain_if_owned(
        &self,
        host: &str,
        tenant_id: &str,
        project_id: &str,
    ) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let removed = {
            let mut table = txn.open_table(domain_table(host))?;
            let owned = match table.get(host)? {
                Some(v) => serde_json::from_slice::<DomainRecord>(v.value())
                    .is_ok_and(|r| r.tenant_id == tenant_id && r.project_id == project_id),
                None => false,
            };
            let removed = if owned {
                table.remove(host)?.map(|v| v.value().to_vec())
            } else {
                None
            };
            if let Some(bytes) = &removed {
                let mut generations = txn.open_table(CLAIM_GENERATIONS)?;
                rotate_if_verified_wildcard(&mut generations, bytes)?;
            }
            removed.is_some()
        };
        txn.commit()?;
        Ok(removed)
    }

    /// Every routable-kind domain record, exact and wildcard. Skipped (with a warning)
    /// rather than failing the listing — boot builds the proxy's domain map from this,
    /// and one bad row must not 404 every tenant: undecodable rows, rows of a kind from
    /// a newer binary ([`DomainKind::Unknown`]), and any row sitting in the wrong table
    /// (a `*` key in DOMAINS is what a pre-wildcard binary's grandfathering leaves —
    /// see [`Store::purge_invalid_domain_rows`]).
    pub fn list_all_domains(&self) -> Result<Vec<DomainRecord>> {
        let txn = self.db.begin_read()?;
        let mut out = Vec::new();
        for def in [DOMAINS, WILDCARD_DOMAINS] {
            let table = txn.open_table(def)?;
            for entry in table.iter()? {
                let (key, value) = entry?;
                match serde_json::from_slice::<DomainRecord>(value.value()) {
                    Ok(r) if r.kind == DomainKind::PlatformMail => {}
                    Ok(r) if r.kind == DomainKind::Unknown => tracing::warn!(host = %key.value(),
                        "skipping domain record of an unknown kind"),
                    Ok(r) if check_domain_table(&r).is_err() => tracing::warn!(host = %key.value(),
                        "skipping domain record stored in the wrong table"),
                    Ok(r) => out.push(r),
                    Err(e) => tracing::warn!(host = %key.value(), error = %e,
                        "skipping undecodable domain record"),
                }
            }
        }
        Ok(out)
    }

    /// Boot-time repair of rows no current code path writes (run before the domain map
    /// is built). Removes (1) any DOMAINS row whose key contains `*`: the only writer is
    /// a pre-wildcard binary's grandfathering after a rollback, which recreates cached
    /// hosts as Active with NO DNS proof; (2) any wildcard row whose project is gone or
    /// changed owner — a pre-wildcard binary deleting a project never sees this table.
    /// A wildcard row this binary can't DECODE is left alone (warned): it may be a newer
    /// binary's data surviving a rollback, and deleting it would lose it for good. Also
    /// strips `*` hosts from every `project.domains` cache (see `refresh_domain_cache`).
    /// Returns how many domain rows were removed.
    pub fn purge_invalid_domain_rows(&self) -> Result<usize> {
        let owners: std::collections::HashMap<String, Option<String>> = self
            .list_projects()?
            .into_iter()
            .map(|p| (p.id.clone(), p.tenant_id.clone()))
            .collect();
        let txn = self.db.begin_write()?;
        let removed = {
            let mut exact = txn.open_table(DOMAINS)?;
            let mut doomed_exact = Vec::new();
            for entry in exact.iter()? {
                let (k, _) = entry?;
                if k.value().contains('*') {
                    doomed_exact.push(k.value().to_string());
                }
            }
            for k in &doomed_exact {
                exact.remove(k.as_str())?;
            }
            let mut wild = txn.open_table(WILDCARD_DOMAINS)?;
            let mut doomed_wild = Vec::new();
            for entry in wild.iter()? {
                let (k, v) = entry?;
                match serde_json::from_slice::<DomainRecord>(v.value()) {
                    Ok(r) if owners.get(&r.project_id) == Some(&Some(r.tenant_id.clone())) => {}
                    Ok(_) => doomed_wild.push(k.value().to_string()),
                    Err(e) => tracing::warn!(host = %k.value(), error = %e,
                        "keeping undecodable wildcard row (not purged)"),
                }
            }
            let mut generations = txn.open_table(CLAIM_GENERATIONS)?;
            for k in &doomed_wild {
                let removed = wild.remove(k.as_str())?.map(|v| v.value().to_vec());
                if let Some(bytes) = &removed {
                    rotate_if_verified_wildcard(&mut generations, bytes)?;
                }
            }
            for k in doomed_exact.iter().chain(&doomed_wild) {
                tracing::warn!(host = %k, "purged invalid domain row");
            }
            doomed_exact.len() + doomed_wild.len()
        };
        txn.commit()?;
        for p in self.list_projects()? {
            if p.domains.iter().any(|h| h.contains('*')) {
                match self.change_project(&p, |p| p.domains.retain(|h| !h.contains('*'))) {
                    // Deleted / re-registered since the list: nothing of this copy to fix.
                    Err(e) if is_project_write_conflict(&e) => {}
                    r => drop(r?),
                }
            }
        }
        Ok(removed)
    }

    /// The HMAC key for wildcard claim proofs, minted on first use (in one write txn, so
    /// concurrent first calls agree) and kept for the life of the store.
    pub fn domain_claim_secret(&self) -> Result<Vec<u8>> {
        const NAME: &str = "domain_claims";
        {
            let txn = self.db.begin_read()?;
            let t = txn.open_table(PLATFORM_SECRETS)?;
            if let Some(v) = t.get(NAME)? {
                return Ok(v.value().to_vec());
            }
        }
        let txn = self.db.begin_write()?;
        let secret = {
            let mut t = txn.open_table(PLATFORM_SECRETS)?;
            let existing = t.get(NAME)?.map(|v| v.value().to_vec());
            match existing {
                Some(v) => v,
                None => {
                    let fresh = auth::generate_secret_bytes();
                    t.insert(NAME, fresh.as_slice())?;
                    fresh
                }
            }
        };
        txn.commit()?;
        Ok(secret)
    }

    pub fn list_domains_for_project(&self, project_id: &str) -> Result<Vec<DomainRecord>> {
        Ok(self
            .list_all_domains()?
            .into_iter()
            .filter(|d| d.project_id == project_id)
            .collect())
    }

    pub fn list_active_domains_for_project(&self, project_id: &str) -> Result<Vec<DomainRecord>> {
        Ok(self
            .list_domains_for_project(project_id)?
            .into_iter()
            .filter(|d| d.status == DomainStatus::Active)
            .collect())
    }

    /// True if `host` can be claimed: not reserved and not already registered.
    pub fn host_key_available(&self, host: &str) -> Result<bool> {
        if host_is_reserved(host) {
            return Ok(false);
        }
        Ok(self.get_domain(host)?.is_none())
    }
}

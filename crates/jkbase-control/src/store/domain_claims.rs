//! Wildcard-domain claims, claim generations, exclusive activation and the per-tenant
//! ACME order budget.

use super::*;

/// Anti-squat limits for wildcard claims (see [`Store::claim_wildcard`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WildcardLimits {
    /// Unverified wildcard claims one tenant may hold at once.
    pub max_pending_per_tenant: usize,
    /// Wildcards (any status) one tenant may hold — each one is an ACME order stream
    /// on the shared platform account.
    pub max_per_tenant: usize,
    /// Age after which ANOTHER tenant's still-pending claim on the same key may be taken
    /// over.
    pub pending_takeover_secs: u64,
}

impl Default for WildcardLimits {
    fn default() -> Self {
        Self {
            max_pending_per_tenant: 5,
            max_per_tenant: 20,
            pending_takeover_secs: 15 * 60,
        }
    }
}

/// Per-tenant ACME order budget (every custom/wildcard cert order, issuance or renewal,
/// success or failure, is charged to the owning tenant). Two sliding windows: the daily
/// budget, and a short-window **fair share** so one tenant can't take more than a slice
/// of the global per-3h tenant bucket and starve everyone else's issuance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcmeOrderBudget {
    pub max_orders: usize,
    pub window_secs: u64,
    pub share_max: usize,
    pub share_window_secs: u64,
}

impl Default for AcmeOrderBudget {
    fn default() -> Self {
        Self {
            max_orders: 20,
            window_secs: 24 * 60 * 60,
            // A quarter of the default 60-per-3h global tenant bucket.
            share_max: 15,
            share_window_secs: 3 * 60 * 60,
        }
    }
}

/// Result of [`Store::claim_wildcard`].
#[derive(Debug)]
pub enum WildcardClaim {
    Claimed,
    /// Took over another tenant's stale pending claim (returned).
    Replaced(Box<DomainRecord>),
    /// Held (Active, fresh-pending, or already this tenant's).
    Taken(Box<DomainRecord>),
    PendingCapReached,
    TotalCapReached,
    /// `record.project_id` no longer exists, or is no longer the claimant's: nothing written.
    ProjectGone,
}

fn claim_generation_key(tenant_id: &str, host: &str) -> String {
    format!("{tenant_id}\0{host}")
}

/// Bump the claim-proof generation of a removed row's owner iff it was a VERIFIED
/// wildcard. An undecodable row rotates nothing (it can't have been proven by us).
pub(super) fn rotate_if_verified_wildcard(
    generations: &mut redb::Table<&str, u64>,
    removed: &[u8],
) -> Result<()> {
    let Ok(r) = serde_json::from_slice::<DomainRecord>(removed) else {
        return Ok(());
    };
    if r.kind == DomainKind::Wildcard && r.status == DomainStatus::Active {
        let key = claim_generation_key(&r.tenant_id, &r.host);
        let next = generations
            .get(key.as_str())?
            .map(|v| v.value())
            .unwrap_or(0)
            .wrapping_add(1);
        generations.insert(key.as_str(), next)?;
    }
    Ok(())
}

/// Order timestamps still inside the longer budget window (oldest first).
fn acme_stamps(raw: Option<Vec<u8>>, now: u64, budget: &AcmeOrderBudget) -> Vec<u64> {
    let keep = budget.window_secs.max(budget.share_window_secs);
    let mut v: Vec<u64> = raw
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    v.retain(|&t| now < t.saturating_add(keep));
    v.sort_unstable();
    v
}

/// When the next order fits under BOTH windows (`None` = it fits now).
fn acme_retry_at(stamps: &[u64], now: u64, budget: &AcmeOrderBudget) -> Option<u64> {
    let frees_at = |max: usize, window: u64| -> Option<u64> {
        let inside: Vec<u64> = stamps
            .iter()
            .copied()
            .filter(|&t| now < t.saturating_add(window))
            .collect();
        if max == 0 {
            // A zero budget (tenant certs disabled): denied for a full window.
            return Some(now.saturating_add(window));
        }
        if inside.len() < max {
            return None;
        }
        // The slot that frees next is the one that makes room for one more order.
        Some(inside[inside.len() - max].saturating_add(window))
    };
    let daily = frees_at(budget.max_orders, budget.window_secs);
    let share = frees_at(budget.share_max, budget.share_window_secs);
    daily.max(share)
}

impl Store {
    /// Claim a wildcard under the anti-squat rules, all in ONE write txn:
    /// - a free key is claimed, subject to the tenant's pending + total caps;
    /// - ANOTHER tenant's PENDING claim older than `limits.pending_takeover_secs` is
    ///   replaced (a claim proves nothing, so an idle one can't lock the real owner out;
    ///   the grace keeps a claimant who is mid-DNS-setup from being bumped by a bot).
    ///   Whoever proves DNS first then wins — verify re-checks the row in its txn;
    /// - an Active claim, the tenant's own claim, or a fresh pending one is `Taken`;
    /// - and nothing lands unless `record.project_id` is still a live project owned by
    ///   `record.tenant_id` (`ProjectGone`), so a claim racing the project's delete can't end
    ///   up on a dead id or on the next owner's same-slug project.
    pub fn claim_wildcard(
        &self,
        record: &DomainRecord,
        limits: &WildcardLimits,
        now: u64,
    ) -> Result<WildcardClaim> {
        check_domain_table(record)?;
        anyhow::ensure!(record.kind == DomainKind::Wildcard, "not a wildcard record");
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, &record.project_id, &record.tenant_id)? {
            return Ok(WildcardClaim::ProjectGone); // txn dropped ⇒ aborted
        }
        let outcome = {
            let mut table = txn.open_table(WILDCARD_DOMAINS)?;
            let (mut pending, mut total) = (0usize, 0usize);
            for entry in table.iter()? {
                let (_k, v) = entry?;
                let Ok(r) = serde_json::from_slice::<DomainRecord>(v.value()) else {
                    continue;
                };
                if r.tenant_id == record.tenant_id {
                    total += 1;
                    if r.status == DomainStatus::Pending {
                        pending += 1;
                    }
                }
            }
            let existing: Option<DomainRecord> = match table.get(record.host.as_str())? {
                Some(v) => Some(serde_json::from_slice(v.value())?),
                None => None,
            };
            let replaceable = |r: &DomainRecord| {
                r.status == DomainStatus::Pending
                    && r.tenant_id != record.tenant_id
                    && now.saturating_sub(r.created_at) >= limits.pending_takeover_secs
            };
            match existing {
                Some(r) if !replaceable(&r) => WildcardClaim::Taken(Box::new(r)),
                _ if pending >= limits.max_pending_per_tenant => WildcardClaim::PendingCapReached,
                _ if total >= limits.max_per_tenant => WildcardClaim::TotalCapReached,
                prev => {
                    let data = serde_json::to_vec(record)?;
                    table.insert(record.host.as_str(), data.as_slice())?;
                    match prev {
                        Some(r) => WildcardClaim::Replaced(Box::new(r)),
                        None => WildcardClaim::Claimed,
                    }
                }
            }
        };
        txn.commit()?;
        Ok(outcome)
    }

    /// Current generation of `tenant_id`'s claim proof for `host` (0 if never rotated).
    pub fn claim_generation(&self, tenant_id: &str, host: &str) -> Result<u64> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(CLAIM_GENERATIONS)?;
        Ok(t.get(claim_generation_key(tenant_id, host).as_str())?
            .map(|v| v.value())
            .unwrap_or(0))
    }

    /// Flip the claim `record` (as read before verify's DNS wait) to Active. See
    /// [`Store::activate_claim`].
    pub fn activate_domain_exclusive(
        &self,
        record: &DomainRecord,
        conflicts: &[String],
    ) -> Result<Activation> {
        self.activate_claim(record, record, conflicts, None)
    }

    /// In ONE write txn over both domain tables: require the row at `activate.host` to
    /// still be exactly `expected` — the pending claim read before verify's DNS wait
    /// (same tenant, project, token, still Pending), so a removal, project delete or
    /// takeover during the wait is never undone by a stale write-back; refuse if a
    /// DIFFERENT tenant than `activate`'s holds an Active record under any `conflicts`
    /// key (`B` vs `*.B` prove the same DNS node); then write `activate` as Active.
    ///
    /// `expected` differs from `activate` only for a proof-wins takeover: `expected` is
    /// ANOTHER tenant's pending wildcard claim and `activate` is the verifying tenant's
    /// own claim, whose DNS proof was just checked. `max_wildcards` then also caps the
    /// verifying tenant's wildcard count.
    pub fn activate_claim(
        &self,
        expected: &DomainRecord,
        activate: &DomainRecord,
        conflicts: &[String],
        max_wildcards: Option<usize>,
    ) -> Result<Activation> {
        check_domain_table(activate)?;
        anyhow::ensure!(expected.host == activate.host, "activation host mismatch");
        let txn = self.db.begin_write()?;
        let outcome = {
            let mut exact = txn.open_table(DOMAINS)?;
            let mut wild = txn.open_table(WILDCARD_DOMAINS)?;
            let read = |t: &redb::Table<&str, &[u8]>, k: &str| -> Result<Option<DomainRecord>> {
                match t.get(k)? {
                    Some(v) => Ok(Some(serde_json::from_slice(v.value())?)),
                    None => Ok(None),
                }
            };
            let pick = |k: &str| is_wildcard_key(k);
            let current = if pick(&activate.host) {
                read(&wild, &activate.host)?
            } else {
                read(&exact, &activate.host)?
            };
            let same_claim = current.as_ref().is_some_and(|c| {
                c.status == DomainStatus::Pending
                    && c.kind == expected.kind
                    && c.tenant_id == expected.tenant_id
                    && c.project_id == expected.project_id
                    && c.token == expected.token
            });
            let over_cap = match max_wildcards {
                Some(max) => {
                    let mut n = 0usize;
                    for entry in wild.iter()? {
                        let (_k, v) = entry?;
                        if serde_json::from_slice::<DomainRecord>(v.value())
                            .is_ok_and(|r| r.tenant_id == activate.tenant_id)
                        {
                            n += 1;
                        }
                    }
                    n >= max
                }
                None => false,
            };
            if !same_claim {
                Activation::Stale
            } else if over_cap {
                Activation::OverCap
            } else {
                let mut clash = false;
                for key in conflicts {
                    let other = if pick(key) {
                        read(&wild, key)?
                    } else {
                        read(&exact, key)?
                    };
                    if other.is_some_and(|o| {
                        o.tenant_id != activate.tenant_id && o.status == DomainStatus::Active
                    }) {
                        clash = true;
                        break;
                    }
                }
                if clash {
                    Activation::Conflict
                } else {
                    let mut active = activate.clone();
                    active.status = DomainStatus::Active;
                    let data = serde_json::to_vec(&active)?;
                    let table = if pick(&active.host) {
                        &mut wild
                    } else {
                        &mut exact
                    };
                    table.insert(active.host.as_str(), data.as_slice())?;
                    Activation::Activated
                }
            }
        };
        txn.commit()?;
        Ok(outcome)
    }

    /// Charge one ACME order to `tenant_id` against `budget`: `Ok(None)` = charged, go;
    /// `Ok(Some(t))` = over budget, nothing charged, next slot frees at unix time `t`.
    pub fn charge_tenant_acme_order(
        &self,
        tenant_id: &str,
        now: u64,
        budget: &AcmeOrderBudget,
    ) -> Result<Option<u64>> {
        let txn = self.db.begin_write()?;
        let denied = {
            let mut t = txn.open_table(TENANT_ACME_ORDERS)?;
            let mut stamps =
                acme_stamps(t.get(tenant_id)?.map(|v| v.value().to_vec()), now, budget);
            match acme_retry_at(&stamps, now, budget) {
                Some(at) => Some(at),
                None => {
                    stamps.push(now);
                    t.insert(tenant_id, serde_json::to_vec(&stamps)?.as_slice())?;
                    None
                }
            }
        };
        txn.commit()?;
        Ok(denied)
    }

    /// When `tenant_id` may next order (`None` = it may now). Read-only.
    pub fn tenant_acme_retry_at(
        &self,
        tenant_id: &str,
        now: u64,
        budget: &AcmeOrderBudget,
    ) -> Result<Option<u64>> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(TENANT_ACME_ORDERS)?;
        let stamps = acme_stamps(t.get(tenant_id)?.map(|v| v.value().to_vec()), now, budget);
        Ok(acme_retry_at(&stamps, now, budget))
    }
}

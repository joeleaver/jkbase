//! The slow tier's early-deletion ledger (docs/cold-storage-tier-design.md, "Metering, quota and
//! money"). A slow object deleted before its 30-day minimum keeps counting toward its owner's slow
//! total and bill until write time + 30 days: otherwise a tenant overwriting one file all month
//! stores almost nothing while we pay 30 days for every version.
//!
//! **Keyed by owner, not project, and never purged with a project.** A tenant could otherwise
//! fill a project, delete it, create another and repeat, each round costing us 30 days. The owner
//! is the project's tenant; a project with no tenant (legacy, operator-made) is its own owner
//! under its id ([`LedgerOwner::of`]). That fallback is safe because the two key spaces are
//! disjoint (`t:` / `p:`): a tenant who later claims the same slug writes and reads `t:` rows
//! only, so it neither inherits the old project's tail nor can it shed its own. The `p:` rows
//! simply run out at their expiry.
//!
//! **Bounded growth.** One row per (owner, UTC write day, project), merged: a deleted object
//! counts its bytes into the row of the day it was WRITTEN, and the row expires 30 days after
//! its latest write. That may extend an early-written object's tail by under one day — in the
//! platform's favour, never the tenant's. Only objects written in the last 30 days can be
//! early-deleted, so an owner holds at most ~31 rows per project that ever had slow objects
//! (and slow is per-project, admin-granted: `slow_storage_bytes_max` defaults to 0).
//!
//! **Idempotent per segment, at any count.** Each counted segment is remembered in
//! [`SLOW_LEDGER_SEEN`], keyed by project and segment id (not owner: a segment is charged once,
//! whoever a later pass thinks owns it), until its own expiry, after which a replay is a no-op
//! anyway (the deletion is no longer early). Nothing is ever counted unremembered: the sweep
//! replays every remote-garbage row each pass, so an id forgotten early would be charged again
//! every pass. The table holds one key per slow segment early-deleted in the last 30 days —
//! each a provider upload by the mover, for which the engine's garbage and the remote-delete
//! queue each hold a row too — and [`Store::prune_slow_ledger`] drops keys past their expiry.

use super::*;

/// The minimum a slow object is billed for, from its write: the price list's
/// (`jkbase_common::slow_tier::PRICING`), so the ledger and the estimate can't disagree.
pub const SLOW_MIN_RETENTION_SECS: u64 = jkbase_common::slow_tier::MIN_BILLED_SECS;
/// Longest segment id accepted (engine ids are short hex; this is a sanity bound).
pub(super) const MAX_SEGMENT_ID: usize = 128;
const DAY: u64 = 86_400;

/// Who an early deletion is charged to. See the module doc for the tenantless fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerOwner<'a> {
    Tenant(&'a str),
    /// A project with no tenant: charged to itself, by id.
    Project(&'a str),
}

impl<'a> LedgerOwner<'a> {
    /// The owner of `project_id`, whose row says `tenant_id`.
    pub fn of(tenant_id: Option<&'a str>, project_id: &'a str) -> Self {
        match tenant_id {
            Some(t) => Self::Tenant(t),
            None => Self::Project(project_id),
        }
    }

    pub(super) fn key(&self) -> Result<String> {
        let (tag, id) = match self {
            Self::Tenant(t) => ("t", *t),
            Self::Project(p) => ("p", *p),
        };
        ensure_plain("ledger owner", id, MAX_ID)?;
        Ok(format!("{tag}:{id}"))
    }
}

/// One merged ledger row: early-deleted slow bytes written on one UTC day, for one project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerRow {
    pub project_id: String,
    pub bytes: u64,
    /// The latest write time (unix secs) among the merged objects: the row counts until this +
    /// [`SLOW_MIN_RETENTION_SECS`].
    pub latest_write: u64,
    /// Records merged into this row.
    pub entries: u64,
}

impl LedgerRow {
    pub fn expires_at(&self) -> u64 {
        self.latest_write.saturating_add(SLOW_MIN_RETENTION_SECS)
    }
}

/// A slow object deleted (or overwritten) before its minimum: what the engine hands over.
#[derive(Debug, Clone)]
pub struct EarlyDelete<'a> {
    pub owner: LedgerOwner<'a>,
    pub project_id: &'a str,
    /// The engine's segment id: the idempotency key.
    pub segment_id: &'a str,
    pub bytes: u64,
    /// When the object was written to the slow tier (unix secs).
    pub written_at: u64,
}

/// Longest tenant or project id accepted in a key.
pub(super) const MAX_ID: usize = 256;

/// A non-empty id of at most `max` bytes without NUL (the key separator).
pub(super) fn ensure_plain(what: &str, s: &str, max: usize) -> Result<()> {
    anyhow::ensure!(
        !s.is_empty() && s.len() <= max && !s.contains('\0'),
        "invalid {what} {s:?}"
    );
    Ok(())
}

/// `[lo, hi)` covering every key that starts with `{prefix}\0`.
pub(super) fn prefix_range(prefix: &str) -> (String, String) {
    (format!("{prefix}\0"), format!("{prefix}\u{1}"))
}

impl Store {
    /// Record early deletions in one transaction. Returns how many were counted: an entry is
    /// skipped when its segment was already counted, it has no bytes, or it isn't early
    /// (`written_at + 30 days <= now`). A `written_at` in the future is taken as `now`.
    pub fn record_early_deletes(&self, entries: &[EarlyDelete<'_>], now: u64) -> Result<usize> {
        for e in entries {
            e.owner.key()?;
            ensure_plain("project id", e.project_id, MAX_ID)?;
            ensure_plain("segment id", e.segment_id, MAX_SEGMENT_ID)?;
        }
        let txn = self.db.begin_write()?;
        let mut counted = 0;
        {
            let mut rows = txn.open_table(SLOW_LEDGER)?;
            let mut seen = txn.open_table(SLOW_LEDGER_SEEN)?;
            for e in entries {
                let written = e.written_at.min(now);
                let expires = written.saturating_add(SLOW_MIN_RETENTION_SECS);
                if e.bytes == 0 || expires <= now {
                    continue;
                }
                let owner = e.owner.key()?;
                let seen_key = format!("{}\0{}", e.project_id, e.segment_id);
                if seen.get(seen_key.as_str())?.is_some() {
                    continue;
                }
                let row_key = format!("{owner}\0{:010}\0{}", written / DAY, e.project_id);
                let mut row: LedgerRow = match rows.get(row_key.as_str())? {
                    Some(v) => serde_json::from_slice(v.value())?,
                    None => LedgerRow {
                        project_id: e.project_id.to_string(),
                        ..Default::default()
                    },
                };
                row.bytes = row.bytes.saturating_add(e.bytes);
                row.latest_write = row.latest_write.max(written);
                row.entries = row.entries.saturating_add(1);
                seen.insert(seen_key.as_str(), expires)?;
                rows.insert(row_key.as_str(), serde_json::to_vec(&row)?.as_slice())?;
                counted += 1;
            }
        }
        txn.commit()?;
        Ok(counted)
    }

    /// Record one early deletion; `true` if it was counted (see [`Self::record_early_deletes`]).
    pub fn record_early_delete(&self, entry: &EarlyDelete<'_>, now: u64) -> Result<bool> {
        Ok(self.record_early_deletes(std::slice::from_ref(entry), now)? == 1)
    }

    fn ledger_rows(&self, owner: LedgerOwner<'_>) -> Result<Vec<LedgerRow>> {
        let (lo, hi) = prefix_range(&owner.key()?);
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SLOW_LEDGER)?;
        let mut out = Vec::new();
        for entry in table.range(lo.as_str()..hi.as_str())? {
            let (_, v) = entry?;
            out.push(serde_json::from_slice(v.value())?);
        }
        Ok(out)
    }

    /// Early-deleted slow bytes still counting against `owner` at `now`, across all its projects,
    /// deleted ones included: what its slow total and bill add on top of the live objects.
    pub fn tenant_early_delete_bytes(&self, owner: LedgerOwner<'_>, now: u64) -> Result<u64> {
        Ok(self
            .ledger_rows(owner)?
            .iter()
            .filter(|r| r.expires_at() > now)
            .fold(0u64, |acc, r| acc.saturating_add(r.bytes)))
    }

    /// For display: early-deleted slow bytes of `project_id` that counted at some point in the
    /// UTC month containing `now` (their tail hadn't run out by the month's start). Rows are kept
    /// until the month after they expire ([`Self::prune_slow_ledger`]), so this is complete.
    pub fn project_early_delete_bytes_month(
        &self,
        owner: LedgerOwner<'_>,
        project_id: &str,
        now: u64,
    ) -> Result<u64> {
        let month_start = month_start_epoch(now);
        Ok(self
            .ledger_rows(owner)?
            .iter()
            .filter(|r| r.project_id == project_id && r.expires_at() > month_start)
            .fold(0u64, |acc, r| acc.saturating_add(r.bytes)))
    }

    /// For display: `project_id`'s ledger rows that counted at some point in the UTC month
    /// containing `now`, as the cost estimate takes them.
    pub fn project_early_delete_rows(
        &self,
        owner: LedgerOwner<'_>,
        project_id: &str,
        now: u64,
    ) -> Result<Vec<jkbase_common::slow_tier::EarlyDeleteRow>> {
        let month_start = month_start_epoch(now);
        Ok(self
            .ledger_rows(owner)?
            .into_iter()
            .filter(|r| r.project_id == project_id && r.expires_at() > month_start)
            .map(|r| jkbase_common::slow_tier::EarlyDeleteRow {
                bytes: r.bytes,
                written_at: r.latest_write,
                expires_at: r.expires_at(),
            })
            .collect())
    }

    /// Drop ledger rows that ran out before the current month began (kept that long for the
    /// month's display) and remembered segment ids past their expiry. Returns (rows, ids) removed.
    pub fn prune_slow_ledger(&self, now: u64) -> Result<(usize, usize)> {
        let month_start = month_start_epoch(now);
        let txn = self.db.begin_write()?;
        let removed = {
            let mut rows = txn.open_table(SLOW_LEDGER)?;
            let mut seen = txn.open_table(SLOW_LEDGER_SEEN)?;
            let mut stale_rows = Vec::new();
            for entry in rows.iter()? {
                let (k, v) = entry?;
                let row: LedgerRow = serde_json::from_slice(v.value())?;
                if row.expires_at() <= month_start {
                    stale_rows.push(k.value().to_string());
                }
            }
            let mut stale_ids = Vec::new();
            for entry in seen.iter()? {
                let (k, v) = entry?;
                if v.value() <= now {
                    stale_ids.push(k.value().to_string());
                }
            }
            for k in &stale_rows {
                rows.remove(k.as_str())?;
            }
            for k in &stale_ids {
                seen.remove(k.as_str())?;
            }
            (stale_rows.len(), stale_ids.len())
        };
        txn.commit()?;
        Ok(removed)
    }

    /// An owner's slow bytes in force at `now`: the sum over its projects of `project_slow_bytes`
    /// (the live slow bytes the object-store engine reports per project) plus its early-deletion
    /// tail. The quota check and the bill use this; the per-project figure is an input because
    /// the engine, not the control store, owns it. A [`LedgerOwner::Project`] covers that one
    /// project (if it still exists) and its own tail.
    pub fn tenant_slow_bytes_in_force(
        &self,
        owner: LedgerOwner<'_>,
        now: u64,
        mut project_slow_bytes: impl FnMut(&str) -> Result<u64>,
    ) -> Result<u64> {
        let mut total = self.tenant_early_delete_bytes(owner, now)?;
        for p in self.list_projects()? {
            let mine = match owner {
                LedgerOwner::Tenant(t) => p.tenant_id.as_deref() == Some(t),
                LedgerOwner::Project(id) => p.tenant_id.is_none() && p.id == id,
            };
            if mine {
                total = total.saturating_add(project_slow_bytes(&p.id)?);
            }
        }
        Ok(total)
    }
}

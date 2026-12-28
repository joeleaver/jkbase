//! Live projects by owner ([`PROJECTS_BY_OWNER`], `{owner}\0{project_id}` → empty): how the
//! files limit finds an owner's projects without scanning every row on each reservation.
//!
//! Written in the transactions that create and remove a [`PROJECTS`] row. No other write can
//! move a project between owners: [`Store::update_project`] refuses a `tenant_id` change. A
//! binary from before the index (or a restored older snapshot) leaves it behind, so
//! [`reconcile`] rebuilds it at open, and readers still check each entry against its row.

use super::slow_ledger::prefix_range;
use super::txn::ReadTxn;
use super::*;

fn key_of(p: &Project) -> Result<String> {
    let owner = LedgerOwner::of(p.tenant_id.as_deref(), &p.id).key()?;
    Ok(format!("{owner}\0{}", p.id))
}

/// Index a new row, inside the transaction that inserts it.
pub(super) fn add_in(txn: &redb::WriteTransaction, p: &Project) -> Result<()> {
    txn.open_table(PROJECTS_BY_OWNER)?
        .insert(key_of(p)?.as_str(), [].as_slice())?;
    Ok(())
}

/// Drop a removed row's entry, inside the transaction that removes it.
pub(super) fn remove_in(txn: &redb::WriteTransaction, p: &Project) -> Result<()> {
    txn.open_table(PROJECTS_BY_OWNER)?
        .remove(key_of(p)?.as_str())?;
    Ok(())
}

/// The live projects of the owner keyed `owner` ([`LedgerOwner::key`]). An entry whose row is
/// gone or now names another owner is skipped: it must never lend a deleted project's quota. One whose
/// row can't be read is named: it lends none either, but it is there.
pub(super) fn projects_in(txn: &impl ReadTxn, owner: &str) -> Result<Projects> {
    let (lo, hi) = prefix_range(owner);
    let rows = txn.read_table(PROJECTS)?;
    let mut out = Projects::default();
    for e in txn
        .read_table(PROJECTS_BY_OWNER)?
        .range(lo.as_str()..hi.as_str())?
    {
        let (k, _) = e?;
        let id = &k.value()[owner.len() + 1..];
        let Some(v) = rows.get(id)? else { continue };
        let Ok(p) = serde_json::from_slice::<Project>(v.value()) else {
            out.unread.push(id.to_string());
            continue;
        };
        if key_of(&p)? == k.value() {
            out.read.push(p);
        }
    }
    Ok(out)
}

/// Make the index exactly match [`PROJECTS`]: add what's missing, drop what's stale.
/// Idempotent. A row that won't decode or has an unkeyable owner is skipped (and logged): open
/// must not fail on it, and it has no owner to lend quota to. Returns (added, dropped).
pub(super) fn reconcile(txn: &redb::WriteTransaction) -> Result<(usize, usize)> {
    let mut want = std::collections::BTreeSet::new();
    for e in txn.open_table(PROJECTS)?.iter()? {
        let (k, v) = e?;
        match serde_json::from_slice::<Project>(v.value())
            .map_err(anyhow::Error::from)
            .and_then(|p| key_of(&p))
        {
            Ok(key) => {
                want.insert(key);
            }
            Err(e) => tracing::warn!(project = %k.value(), error = %e,
                "project row not indexed by owner"),
        }
    }
    let mut index = txn.open_table(PROJECTS_BY_OWNER)?;
    let mut dropped = 0;
    index.retain(|k, _| {
        let keep = want.remove(k);
        dropped += usize::from(!keep);
        keep
    })?;
    for key in &want {
        index.insert(key.as_str(), [].as_slice())?;
    }
    Ok((want.len(), dropped))
}

//! Deleting remote garbage (design, "Deletion"). Two sources, one way to delete a copy
//! ([`delete_every_version`]: every version and delete marker of its name, a missing name
//! counting as deleted):
//!
//! - **A live project's index** ([`drain_project`]): `claim_remote_due` hands out retired
//!   segments and stale pending rows (a mover that died, possibly before it learned any
//!   version). Once every copy of a row is deleted, the row is recorded in the slow ledger
//!   ([`record_retired`]) and only THEN confirmed: the confirmation removes the last durable
//!   record of the segment's size and write time, which the 30-day minimum is charged from.
//!   Copies of a move that never swapped in (`never_live`: failed, timed out, abandoned, or
//!   lost to the customer's overwrite) are deleted the same way but charged to no one: the
//!   object never left local disk, so an OVH outage retried hourly can't bill a tenant for
//!   every attempt.
//!   Runs under the project's write gate, so it never races a project delete's handover.
//! - **The control store's queue** ([`drain_queue`]), for deleted projects and the provider
//!   check's orphans. Leased per target; each entry is done or failed with backoff, never
//!   dropped. Its ledger rows were written when it was queued (`slow::handover`).

use super::config::{SlowTargets, Target};
use super::stats::SlowStats;
use super::versions::delete_every_version;
use super::{now_secs, remote_key};
use crate::objectstore_service::slow::ledger::{Retired, record_retired};
use anyhow::{Context, Result, anyhow};
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::Store;
use jkbase_objectstore::{ObjectStore, RemoteCopy, RemoteGarbage};
use tracing::warn;

/// Garbage rows per claim from a project's index.
const CLAIM: usize = 256;
/// Queue entries claimed per target per call, and how long a claim is ours. A delete is a
/// version listing plus one delete per version, each retried by the client for up to ~30 s,
/// so 64 entries fit the lease many times over; the pass also stops taking entries once
/// [`LEASE_MARGIN`] of the lease is all that is left, so it never works on one another
/// claimer may hold. Entries it didn't reach are simply claimed again when the lease ends.
const QUEUE_CLAIM: usize = 64;
pub(crate) const QUEUE_LEASE_SECS: u64 = 3600;
/// Lease time an entry must still have before the pass starts deleting it: well over the
/// longest one delete can run.
const LEASE_MARGIN: std::time::Duration = std::time::Duration::from_secs(15 * 60);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct DrainReport {
    /// Segments (index) or entries (queue) whose every copy is now gone.
    pub(crate) deleted: usize,
    /// Left for a later pass: a copy that failed, or a target no longer configured.
    pub(crate) left: usize,
    /// The project was being deleted: nothing was touched.
    pub(crate) skipped: bool,
}

/// Delete one copy, by its name.
async fn delete_copy(target: &Target, copy: &RemoteCopy) -> Result<()> {
    let key = remote_key(&copy.object_id)
        .ok_or_else(|| anyhow!("copy at {} has no valid object id", copy.target))?;
    delete_every_version(&target.client, &key, &copy.version_id)
        .await
        .with_context(|| format!("deleting at {}", target.name))?;
    Ok(())
}

/// One pass over `project_id`'s remote garbage (`store` = its current root).
pub(crate) async fn drain_project(
    control: &Store,
    gates: &ProjectWriteGates,
    targets: &SlowTargets,
    stats: &SlowStats,
    store: &ObjectStore,
    project_id: &str,
) -> Result<DrainReport> {
    let mut report = DrainReport::default();
    let Some(_gate) = gates.try_enter(project_id) else {
        report.skipped = true;
        return Ok(report);
    };
    // Owner at deletion: a project re-assigned since keeps the ledger with its owner.
    let tenant = control
        .get_project(project_id)?
        .ok_or_else(|| anyhow!("no project {project_id}"))?
        .tenant_id;
    // `claim_remote_due` hands a row out again until it is confirmed: one claim per pass, so
    // a row that keeps failing doesn't loop here.
    let claimed = store.claim_remote_due(CLAIM).await?;
    let mut done: Vec<&RemoteGarbage> = Vec::new();
    for g in &claimed {
        if delete_all_copies(targets, stats, project_id, g).await {
            done.push(g);
        } else {
            report.left += 1;
        }
    }
    if done.is_empty() {
        return Ok(report);
    }
    let rows: Vec<Retired<'_>> = done
        .iter()
        .filter(|g| !g.never_live)
        .map(|g| Retired::from(*g))
        .collect();
    record_retired(control, project_id, tenant.as_deref(), &rows)
        .context("slow ledger before confirming remote deletes")?;
    for g in done {
        for c in &g.copies {
            store.confirm_remote_deleted(&g.id, &c.target).await?;
        }
        report.deleted += 1;
    }
    Ok(report)
}

/// Delete every copy of `g`; true if all are gone.
async fn delete_all_copies(
    targets: &SlowTargets,
    stats: &SlowStats,
    project_id: &str,
    g: &RemoteGarbage,
) -> bool {
    let mut all = true;
    for c in &g.copies {
        let Some(t) = targets.get(&c.target) else {
            // Never renamed or removed while it holds copies (config docs). Kept, not leaked.
            warn!(project = %project_id, segment = %g.id, target = %c.target,
                "slow tier: garbage at a target that isn't configured; kept");
            all = false;
            continue;
        };
        match delete_copy(t, c).await {
            Ok(()) => SlowStats::add(&stats.copies_deleted, 1),
            Err(e) => {
                SlowStats::add(&stats.delete_failures, 1);
                warn!(project = %project_id, segment = %g.id, error = %format!("{e:#}"),
                    "slow tier: remote delete failed; retried next pass");
                all = false;
            }
        }
    }
    all
}

/// One pass over the control store's delete queue, every configured target. An entry's
/// `object` is the copy's object id (`slow::handover`, the provider check).
pub(crate) async fn drain_queue(
    control: &Store,
    targets: &SlowTargets,
    stats: &SlowStats,
) -> Result<DrainReport> {
    let mut report = DrainReport::default();
    let lease = std::time::Duration::from_secs(QUEUE_LEASE_SECS);
    for t in targets.targets() {
        let claimed_at = std::time::Instant::now();
        let claimed =
            control.claim_remote_deletes(&t.name, now_secs(), QUEUE_CLAIM, QUEUE_LEASE_SECS)?;
        for entry in claimed {
            if claimed_at.elapsed() + LEASE_MARGIN > lease {
                // Still leased to us: claimed again once the lease ends, never dropped.
                report.left += 1;
                continue;
            }
            let copy = RemoteCopy {
                target: t.name.clone(),
                object_id: entry.object.clone(),
                version_id: String::new(),
                sealed_len: 0,
            };
            match delete_copy(t, &copy).await {
                Ok(()) => {
                    SlowStats::add(&stats.copies_deleted, 1);
                    control.remote_delete_done(&t.name, &entry.object)?;
                    report.deleted += 1;
                }
                Err(e) => {
                    SlowStats::add(&stats.delete_failures, 1);
                    let why = format!("{e:#}");
                    warn!(target = %t.name, object = %entry.object, error = %why,
                        "slow tier: queued remote delete failed; backing off");
                    control.remote_delete_failed(&t.name, &entry.object, now_secs(), &why)?;
                    report.left += 1;
                }
            }
        }
    }
    Ok(report)
}

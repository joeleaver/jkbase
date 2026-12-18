//! The daily provider check (design, "If something goes wrong"): every target's `seg/`
//! listing against every index on the host, matched on the copy's object id (a provider key
//! names no project, so no other match is possible).
//!
//! - **Unknown to every index and older than [`ORPHAN_GRACE`]:** queued for deletion in the
//!   control store (`project_id` [`ORPHAN_PROJECT`], no tenant: no one is charged). A crash
//!   between an upload and its pending row can't happen (the row is written first), so these
//!   come from a lost index, an operator, or a bug, and are only paid for while they stay.
//!   The grace is far beyond [`MAX_MOVE`](super::mover::MAX_MOVE): an upload whose row was
//!   written after the inventory was read is young, and left alone.
//! - **Named by a live index row but absent (or the wrong size) at its target:** logged at
//!   `error` and counted ([`SlowStats::provider_missing`]). With one copy that object is lost
//!   unless its local segments still wait for release: then the object is put back on them
//!   and queued to move afresh ([`ObjectStore::restore_local`]). Index rows are never
//!   deleted for it.
//! - **Keys outside the `seg/<object id>` pattern:** logged, never touched.
//!
//! The inventory is read BEFORE the listing: anything written after it is younger than the
//! grace. A target's `seg/` prefix must be this host's alone, and the check must not run
//! while an index is being restored from a backup (that index's objects are unknown until
//! it is back).

use super::config::{SlowTargets, Target};
use super::stats::SlowStats;
use super::{SEG_PREFIX, now_secs, object_id_of, remote_key};
use anyhow::Result;
use jkbase_control::store::{RemoteDeleteRequest, Store};
use jkbase_objectstore::{ObjectStore, RemoteState, RestoreOutcome};
use jkbase_s3::VersionKind;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{error, warn};

/// How old an unknown provider object must be before it is deleted.
pub(crate) const ORPHAN_GRACE: u64 = 24 * 3600;
/// The queue's `project_id` for an object no index names.
pub(crate) const ORPHAN_PROJECT: &str = "-";

/// One project's store, as the wiring lists them. The list must hold EVERY project with a
/// store on this host: a store left out makes its objects look unknown. Fail the check
/// rather than return a partial list.
pub(crate) struct KnownStore {
    pub(crate) project_id: String,
    pub(crate) store: Arc<ObjectStore>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CheckReport {
    /// Provider objects (names) seen, per all targets.
    pub(crate) listed: usize,
    /// Unknown old names queued for deletion, and unknown young ones left.
    pub(crate) orphans_queued: usize,
    pub(crate) orphans_young: usize,
    /// Keys under `seg/` that aren't ours.
    pub(crate) foreign: usize,
    /// Live copies the provider lacks, and how many of those objects went back to local.
    pub(crate) missing: usize,
    pub(crate) restored: usize,
}

/// A live copy the index expects at a target.
struct Expected {
    store: usize,
    segment: String,
    version: String,
    sealed_len: u64,
}

/// Run the check over every target. `stores` is every project store on the host (see
/// [`KnownStore`]).
pub(crate) async fn check(
    control: &Store,
    targets: &SlowTargets,
    stats: &SlowStats,
    stores: &[KnownStore],
) -> Result<CheckReport> {
    // Inventory first: every object id any index names, and the live copies it expects.
    let mut known: HashSet<String> = HashSet::new();
    let mut expected: HashMap<(String, String), Expected> = HashMap::new();
    for (i, k) in stores.iter().enumerate() {
        for r in k.store.all_remote_ids().await? {
            for c in &r.copies {
                known.insert(c.object_id.clone());
                if r.state == RemoteState::Live {
                    expected.insert(
                        (c.target.clone(), c.object_id.clone()),
                        Expected {
                            store: i,
                            segment: r.id.clone(),
                            version: c.version_id.clone(),
                            sealed_len: c.sealed_len,
                        },
                    );
                }
            }
        }
    }
    let mut report = CheckReport::default();
    let now = now_secs();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for t in targets.targets() {
        let mut orphans: HashMap<String, u64> = HashMap::new();
        t.client
            .for_each_version_page(SEG_PREFIX, |page| {
                for v in page {
                    let Some(oid) = object_id_of(&v.key) else {
                        report.foreign += 1;
                        warn!(target = %t.name, key = %v.key, "slow tier: a key under seg/ we don't write");
                        continue;
                    };
                    if v.kind == VersionKind::Object {
                        report.listed += 1;
                    }
                    if known.contains(oid) {
                        if v.kind == VersionKind::Object {
                            seen.insert((t.name.clone(), format!("{oid}\0{}", v.version_id)));
                        }
                    } else if now.saturating_sub(v.last_modified) > ORPHAN_GRACE {
                        *orphans.entry(oid.to_string()).or_default() += v.size;
                    } else {
                        report.orphans_young += 1;
                    }
                }
                Ok(())
            })
            .await?;
        report.orphans_queued += queue_orphans(control, t, &orphans)?;
    }
    SlowStats::add(&stats.provider_orphans, report.orphans_queued as u64);

    for ((target, oid), e) in &expected {
        if targets.get(target).is_none()
            || seen.contains(&(target.clone(), format!("{oid}\0{}", e.version)))
        {
            continue;
        }
        if !confirm_missing(targets, target, oid, e).await {
            continue;
        }
        report.missing += 1;
        SlowStats::add(&stats.provider_missing, 1);
        let k = &stores[e.store];
        let outcome = k.store.restore_local(&e.segment).await?;
        error!(project = %k.project_id, segment = %e.segment, %target, ?outcome,
            "slow tier: provider lacks a live copy");
        if outcome == RestoreOutcome::Restored {
            report.restored += 1;
        }
    }
    Ok(report)
}

/// A copy the listing didn't show: `HEAD` its exact version (the listing may have raced a
/// delete, an overwrite, or a page boundary). True only if it is really gone or the wrong
/// size; an error means "don't know", and nothing is done.
async fn confirm_missing(targets: &SlowTargets, target: &str, oid: &str, e: &Expected) -> bool {
    let (Some(t), Some(key)) = (targets.get(target), remote_key(oid)) else {
        return false;
    };
    match t.client.head(&key, Some(&e.version)).await {
        Ok(Some(h)) => h.size != e.sealed_len,
        Ok(None) => true,
        Err(err) => {
            warn!(%target, error = %err, "slow tier: provider check couldn't confirm a copy");
            false
        }
    }
}

fn queue_orphans(control: &Store, t: &Target, orphans: &HashMap<String, u64>) -> Result<usize> {
    if orphans.is_empty() {
        return Ok(0);
    }
    let batch: Vec<RemoteDeleteRequest<'_>> = orphans
        .iter()
        .map(|(oid, bytes)| RemoteDeleteRequest {
            target: &t.name,
            object: oid,
            bytes: *bytes,
            project_id: ORPHAN_PROJECT,
            tenant_id: None,
        })
        .collect();
    for (oid, bytes) in orphans {
        warn!(target = %t.name, object = %oid, bytes, "slow tier: provider object no index names; queued for deletion");
    }
    control.enqueue_remote_deletes(&batch, now_secs())?;
    Ok(orphans.len())
}

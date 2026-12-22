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
//! - **Keys outside the `seg/<object id>` pattern:** logged, never touched. (The listing is by
//!   slice, below, so only those starting with a hex digit are seen to be logged.)
//!
//! The inventory is read BEFORE the listing: anything written after it is younger than the
//! grace. A target's `seg/` prefix must be this host's alone.
//!
//! **Every index, or no check.** A store left out makes its objects look unknown, and they
//! would be deleted. So the check takes the project list from the control store itself (never
//! from a caller), and fails before deleting anything if any listed project's store won't open.
//! An index being restored from a backup is just as incomplete, so whoever restores one first
//! creates [`RESTORE_MARKER`] in the object-store directory and removes it only once the index
//! is back (and `bump_seq_past` has run); the check refuses to start while it exists, and
//! refuses to queue or restore anything if it appeared meanwhile.
//!
//! **Bounded memory.** The object-id space is walked in [`SHARDS`] slices by the first hex digit
//! of the id: per slice, each index hands over only its records in that slice
//! (`remote_ids_with_prefix`) and each target lists only `seg/<digit>`. Ids are uniformly
//! random, so the check holds about a sixteenth of the host's copies at a time, at the price of
//! reading every index sixteen times a day.

use super::config::{SlowTargets, Target};
use super::stats::SlowStats;
use super::{SEG_PREFIX, now_secs, object_id_of, remote_key};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use jkbase_control::store::{RemoteDeleteRequest, Store};
use jkbase_objectstore::{ObjectStore, RemoteState, RestoreOutcome};
use jkbase_s3::VersionKind;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use tracing::{error, warn};

/// How old an unknown provider object must be before it is deleted.
pub(crate) const ORPHAN_GRACE: u64 = 24 * 3600;
/// The queue's `project_id` for an object no index names.
pub(crate) const ORPHAN_PROJECT: &str = "-";
/// In the object-store directory while any index is being restored from a backup.
pub(crate) const RESTORE_MARKER: &str = ".index-restore";
/// In the object-store directory of a machine whose control store was restored from its off-host
/// copy (`restore-control`), until an operator removes it: the projects' indexes are lost too, so
/// every slow-tier copy looks unknown, and the restored delete queue may name objects that an
/// index still to be restored names again. While it is there nothing in the slow tier is deleted
/// for being unknown or queued.
pub(crate) const NEW_HOST_HOLD: &str = ".new-host-hold";
/// Slices of the object-id space, one hex digit each.
const SHARDS: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

/// Opens a project's store for the check (the wiring hands over the service's cached entry).
#[async_trait]
pub(crate) trait ProjectStores: Send + Sync {
    /// `project_id`'s store, or `None` if the project has no store on this host. An error
    /// fails the whole check: the store's objects would look unknown.
    async fn open(&self, project_id: &str) -> Result<Option<Arc<ObjectStore>>>;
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
    project: usize,
    segment: String,
    version: String,
    sealed_len: u64,
}

/// What every index names in one slice of the id space.
#[derive(Default)]
struct Inventory {
    known: HashSet<String>,
    expected: HashMap<(String, String), Expected>,
}

/// Whether an index is being restored, or many have yet to be. Not knowing is an error.
pub(crate) fn restoring(objectstore_dir: &Path) -> Result<bool> {
    let marked = std::fs::exists(objectstore_dir.join(RESTORE_MARKER))
        .context("checking for an index restore")?;
    Ok(marked || new_host_hold(objectstore_dir)?)
}

/// Whether [`NEW_HOST_HOLD`] is up. Not knowing is an error.
pub(crate) fn new_host_hold(objectstore_dir: &Path) -> Result<bool> {
    std::fs::exists(objectstore_dir.join(NEW_HOST_HOLD)).context("checking for a new host's hold")
}

/// Run the check over every target, for every project the control store lists.
/// `objectstore_dir` is the stores' parent (`<data>/objectstore`), where [`RESTORE_MARKER`] is.
pub(crate) async fn check(
    control: &Store,
    targets: &SlowTargets,
    stats: &SlowStats,
    stores: &dyn ProjectStores,
    objectstore_dir: &Path,
) -> Result<CheckReport> {
    if restoring(objectstore_dir)? {
        bail!("an index is being restored; the provider check waits for it");
    }
    let projects: Vec<String> = control.list_projects()?.into_iter().map(|p| p.id).collect();
    let mut report = CheckReport::default();
    for shard in SHARDS {
        let inv = inventory(stores, &projects, shard).await?;
        check_shard(
            control,
            targets,
            stats,
            stores,
            &projects,
            objectstore_dir,
            shard,
            &inv,
            &mut report,
        )
        .await?;
    }
    Ok(report)
}

/// Every object id any listed index names in `shard`, and the live copies it expects. Read
/// before the listing.
async fn inventory(
    stores: &dyn ProjectStores,
    projects: &[String],
    shard: char,
) -> Result<Inventory> {
    let prefix = shard.to_string();
    let mut inv = Inventory::default();
    for (i, p) in projects.iter().enumerate() {
        let Some(store) = stores
            .open(p)
            .await
            .with_context(|| format!("provider check: opening project {p}'s store"))?
        else {
            continue;
        };
        for r in store.remote_ids_with_prefix(&prefix).await? {
            for c in &r.copies {
                inv.known.insert(c.object_id.clone());
                if r.state == RemoteState::Live {
                    inv.expected.insert(
                        (c.target.clone(), c.object_id.clone()),
                        Expected {
                            project: i,
                            segment: r.id.clone(),
                            version: c.version_id.clone(),
                            sealed_len: c.sealed_len,
                        },
                    );
                }
            }
        }
    }
    Ok(inv)
}

#[allow(clippy::too_many_arguments)]
async fn check_shard(
    control: &Store,
    targets: &SlowTargets,
    stats: &SlowStats,
    stores: &dyn ProjectStores,
    projects: &[String],
    objectstore_dir: &Path,
    shard: char,
    inv: &Inventory,
    report: &mut CheckReport,
) -> Result<()> {
    let now = now_secs();
    let prefix = format!("{SEG_PREFIX}{shard}");
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut orphans: Vec<(&Target, HashMap<String, u64>)> = Vec::new();
    for t in targets.targets() {
        let mut found: HashMap<String, u64> = HashMap::new();
        t.client
            .for_each_version_page(&prefix, |page| {
                for v in page {
                    let Some(oid) = object_id_of(&v.key) else {
                        report.foreign += 1;
                        warn!(target = %t.name, key = %v.key, "slow tier: a key under seg/ we don't write");
                        continue;
                    };
                    if v.kind == VersionKind::Object {
                        report.listed += 1;
                    }
                    if inv.known.contains(oid) {
                        if v.kind == VersionKind::Object {
                            seen.insert((t.name.clone(), format!("{oid}\0{}", v.version_id)));
                        }
                    } else if now.saturating_sub(v.last_modified) > ORPHAN_GRACE {
                        *found.entry(oid.to_string()).or_default() += v.size;
                    } else {
                        report.orphans_young += 1;
                    }
                }
                Ok(())
            })
            .await?;
        orphans.push((t, found));
    }
    // A restore that began while we read would make its index's objects look unknown.
    if restoring(objectstore_dir)? {
        bail!("an index restore began during the provider check; nothing queued or restored");
    }
    for (t, found) in &orphans {
        let n = queue_orphans(control, t, found)?;
        report.orphans_queued += n;
        SlowStats::add(&stats.provider_orphans, n as u64);
    }

    for ((target, oid), e) in &inv.expected {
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
        let project = &projects[e.project];
        let Some(store) = stores.open(project).await? else {
            error!(%project, segment = %e.segment, %target,
                "slow tier: provider lacks a live copy of a project now gone");
            continue;
        };
        let outcome = store.restore_local(&e.segment).await?;
        error!(%project, segment = %e.segment, %target, ?outcome,
            "slow tier: provider lacks a live copy");
        if outcome == RestoreOutcome::Restored {
            report.restored += 1;
        }
    }
    Ok(())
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

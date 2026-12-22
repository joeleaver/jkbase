//! Removing an object-store root without losing its remote segments (design, "Deletion"). The
//! index is the only list of a project's slow-tier segments — live, pending and garbage — so
//! before a root goes, every one moves to the control store's remote-delete queue, which
//! outlives the project, and its early deletes are charged to the owner's ledger. It is also
//! the only list of the off-host backup's files no ledger total holds yet (a send cut by the
//! delete or a crash): those are counted into the owner's backup ledger first
//! (`offsite::files_ledger::count_deleted`, P0-LED-2). Any failure keeps the root: the next pass
//! (a delete's retry, the next boot) tries again. Without this we would pay for unreadable
//! bytes forever, or let a tenant's locked bytes escape its limit.
//!
//! Callers: project delete and the create-time purge (through [`ObjectStoreHooks`], holding the
//! project's drained write gate — what stops the mover) and the boot sweep of unregistered,
//! untombstoned roots ([`reap_orphan_roots`], before any service runs).

use jkbase_common::backup::WaitingFilesPage;
use jkbase_control::api::{
    FilesBackup, HookFuture, ObjectStoreHooks, SlowTierStats, SlowUsage, WaitingRefused,
};
use jkbase_control::store::{LedgerOwner, RemoteDeleteRequest, Store};
use jkbase_objectstore::{ObjectStore, RemoteRecord, RemoteState};
use std::collections::HashSet;
use std::path::Path;
use tracing::{info, warn};

use super::ledger::{Retired, record_retired};
use crate::objectstore_service::ObjectStoreService;
use crate::objectstore_service::request::{is_valid_project_id, now_secs};

/// Hand `project_id`'s remote segments over, then remove `{data_dir}/objectstore/{id}`. `tenant`
/// is charged the early deletes (`None` = the project is its own owner). See the module doc.
pub(crate) async fn hand_over_root(
    control: &Store,
    data_dir: &Path,
    project_id: &str,
    tenant: Option<&str>,
) -> Result<(), String> {
    // The id becomes a path component: never the shared parent, never a traversal.
    if !is_valid_project_id(project_id) {
        return Err(format!("kept {project_id:?}: not a project id"));
    }
    let root = data_dir.join("objectstore").join(project_id);
    if !tokio::fs::try_exists(&root).await.unwrap_or(true) {
        return Ok(());
    }
    // Opening may migrate a layout-1 root first (blocking work); a root that won't open (a
    // corrupt index) is kept for the operator: its list can't be read.
    let opened = {
        let root = root.clone();
        tokio::task::spawn_blocking(move || ObjectStore::open(&root)).await
    };
    let store = match opened {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(format!("kept {}: open: {e}", root.display())),
        Err(e) => return Err(format!("kept {}: open: {e}", root.display())),
    };
    let counted =
        crate::offsite::files_ledger::count_deleted(control, &store, project_id, now_secs()).await;
    let records = store.all_remote_ids().await;
    // Close the index before the tree goes (its last flush must not land in a removed dir).
    let _ = tokio::task::spawn_blocking(move || drop(store)).await;
    counted.map_err(|e| format!("kept {}: backup ledger: {e:#}", root.display()))?;
    let records = records.map_err(|e| format!("kept {}: list remote: {e}", root.display()))?;
    if !records.is_empty() {
        let control = control.clone();
        let (pid, tenant) = (project_id.to_string(), tenant.map(str::to_string));
        tokio::task::spawn_blocking(move || {
            queue_and_charge(&control, &pid, tenant.as_deref(), &records)
        })
        .await
        .map_err(|e| format!("kept {}: {e}", root.display()))?
        .map_err(|e| format!("kept {}: {e}", root.display()))?;
    }
    match tokio::fs::remove_dir_all(&root).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", root.display())),
    }
}

/// The boot sweep's part: hand over and remove every object-store root no registered project
/// owns. No owner is known for such a root, so its id is its own (`LedgerOwner::of`) — except
/// a root whose project is TOMBSTONED (a delete whose cleanup hasn't finished): that one is
/// skipped, left to the delete's retry, which charges the owner the tombstone names. Charging
/// it here would bill the project id instead of the tenant (its tail escaping the tenant's
/// cap), and the retry would then find the root gone. A tombstone list that can't be read
/// keeps every root this pass.
pub(crate) async fn reap_orphan_roots(
    control: &Store,
    data_dir: &Path,
    is_registered: impl Fn(&str) -> bool,
) {
    let tombstoned: HashSet<String> = match control.list_project_tombstones() {
        Ok(t) => t.into_iter().map(|t| t.project_id).collect(),
        Err(e) => {
            warn!(error = %e, "project tombstones unreadable: orphaned object-store roots kept this boot");
            return;
        }
    };
    let Ok(entries) = std::fs::read_dir(data_dir.join("objectstore")) else {
        return;
    };
    for entry in entries.flatten().collect::<Vec<_>>() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        if is_registered(&id) || tombstoned.contains(&id) {
            continue;
        }
        match hand_over_root(control, data_dir, &id, None).await {
            Ok(()) => info!(project = %id, artifact = "objectstore", "reaped orphaned dir"),
            Err(e) => warn!(project = %id, error = %e,
                "orphaned object-store root KEPT: its slow-tier segments could not be handed over"),
        }
    }
}

/// Charge the early deletes (live objects and garbage; pending copies, and garbage of moves that
/// never swapped in, were never the tenant's object on the slow tier), then queue every copy of every segment in one transaction. Both are idempotent, so
/// a pass that fails after either is simply run again.
fn queue_and_charge(
    control: &Store,
    project_id: &str,
    tenant: Option<&str>,
    records: &[RemoteRecord],
) -> anyhow::Result<()> {
    let charged: Vec<Retired<'_>> = records
        .iter()
        .filter(|r| r.state != RemoteState::Pending && !r.never_live)
        .map(|r| Retired {
            id: &r.id,
            size: r.size,
            written: r.written,
        })
        .collect();
    record_retired(control, project_id, tenant, &charged)?;
    // One entry per copy, by its provider object name. Targets are versioned buckets, so the
    // drainer deletes every version of that name (it is unique to the segment copy).
    let batch: Vec<RemoteDeleteRequest<'_>> = records
        .iter()
        .flat_map(|r| {
            r.copies.iter().map(move |c| RemoteDeleteRequest {
                target: &c.target,
                object: &c.object_id,
                bytes: r.size,
                project_id,
                tenant_id: tenant,
            })
        })
        .collect();
    control.enqueue_remote_deletes(&batch, now_secs())?;
    Ok(())
}

impl ObjectStoreHooks for ObjectStoreService {
    fn evict(&self, project_id: &str) {
        self.invalidate(project_id);
    }

    fn release_root<'a>(
        &'a self,
        project_id: &'a str,
        tenant_id: Option<&'a str>,
    ) -> HookFuture<'a, Result<(), String>> {
        Box::pin(async move {
            // The cached entry goes first, so no request reuses the incarnation being removed,
            // and is closed before the handover opens the root and removes it.
            self.evict_now(project_id).await;
            hand_over_root(&self.control, &self.data_dir, project_id, tenant_id).await
        })
    }

    fn slow_usage<'a>(&'a self, project_id: &'a str) -> HookFuture<'a, Result<SlowUsage, String>> {
        Box::pin(async move {
            let project = self
                .control
                .get_project(project_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no project {project_id}"))?;
            let t = self
                .project_tier_usage(project_id)
                .await
                .map_err(|r| r.msg)?;
            let owner = LedgerOwner::of(project.tenant_id.as_deref(), project_id);
            let budget = self.owner_budget(owner).await.map_err(|r| r.msg)?;
            Ok(SlowUsage {
                local_bytes: t.local_bytes,
                moved_bytes: t.slow_bytes,
                pending_bytes: t.slow_pending_bytes,
                objects: t.slow_objects,
                pending_objects: t.slow_pending_objects,
                awaiting_release_bytes: self.awaiting_release_bytes(project_id).await?,
                owner_in_force_bytes: budget.in_force,
                owner_cap_bytes: budget.cap,
            })
        })
    }

    fn backup_files<'a>(
        &'a self,
        project_id: &'a str,
    ) -> HookFuture<'a, Result<Option<FilesBackup>, String>> {
        Box::pin(self.files_waiting(project_id))
    }

    fn backup_waiting<'a>(
        &'a self,
        project_id: &'a str,
        cursor: Option<&'a str>,
        limit: usize,
    ) -> HookFuture<'a, Result<WaitingFilesPage, WaitingRefused>> {
        Box::pin(self.files_waiting_page(project_id, cursor, limit))
    }

    fn slow_tier_stats(&self) -> Option<SlowTierStats> {
        self.slow_tier().map(super::tier::SlowTier::report)
    }
}

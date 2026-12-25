//! Waking a project on demand: the single-flight wake entry points, the guard that resets a failed
//! `Waking`, the proxy's two wake seams (app VM / DB reach plane), and the restore-vs-cold-boot
//! decision.

use crate::boot_reconcile::project_can_wake;
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::project_facts::db_reach_target_vm;
use crate::wake_vm::wake_project_inner;
use crate::{rootfs_cas, vm_identity};
use anyhow::Result;
use jkbase_common::routing::vm_key;
use jkbase_control::store::{ProjectState, SnapshotMeta};
use jkbase_proxy::DomainMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// The `Waking` lifecycle of the task elected to drive a wake, which must not outlive it: left
/// behind, it makes every later wake wait for nobody until the service restarts (incident: nlnwt).
/// The driver ends it with [`Self::failed`] or [`Self::commit`]; if it panics, Drop does. Drop can't
/// await the async mutex, so it spawns the reset (eventually-consistent). Only an entry that is
/// STILL `Waking` is touched, so it can't stomp a concurrent transition.
pub(crate) struct WakingGuard {
    platform: Arc<Mutex<PlatformState>>,
    project_id: String,
    committed: bool,
}

impl WakingGuard {
    pub(crate) fn new(platform: Arc<Mutex<PlatformState>>, project_id: String) -> Self {
        Self {
            platform,
            project_id,
            committed: false,
        }
    }
    /// The wake reached `Running`; disarm the reset.
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
    /// The wake failed: throttle the next one and end `Waking` in one step, so that nobody starts
    /// another boot in between.
    pub(crate) async fn failed(self) {
        let mut plat = self.platform.lock().await;
        plat.wake_failures
            .insert(self.project_id.clone(), std::time::Instant::now());
        end_waking(&mut plat, &self.project_id);
        drop(plat);
        self.commit();
    }
}

/// `Running` if the VM is there after all (a wake of a VM without a route), else no state: the next
/// request boots it.
fn end_waking(plat: &mut PlatformState, id: &str) {
    if plat.vm_states.get(id) != Some(&VmLifecycle::Waking) {
        return;
    }
    if plat.vms.contains_key(id) {
        plat.vm_states.insert(id.to_string(), VmLifecycle::Running);
    } else {
        plat.vm_states.remove(id);
        plat.vm_rootfs_hashes.remove(id);
    }
}

impl Drop for WakingGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let platform = self.platform.clone();
        let pid = self.project_id.clone();
        tokio::spawn(async move {
            end_waking(&mut *platform.lock().await, &pid);
        });
    }
}

/// How long after a failed wake to fast-fail subsequent wakes of the same project, so a broken
/// app (or hostile traffic at a doomed project) can't spin unbounded full boot attempts — each
/// of which bumps the data-disk lease epoch and spawns Firecracker(s). Short enough to keep the
/// self-healing "next request re-drives a boot" property.
pub(crate) const WAKE_BACKOFF: Duration = Duration::from_secs(5);

/// Wake a project, refusing if it is over its bandwidth cap: by the block the metering loop
/// writes before it hibernates one, so a request racing that is refused too.
pub(crate) async fn wake_project(
    project_id: &str,
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    domain_map: DomainMap,
    shipper: Arc<LogShipper>,
) -> std::result::Result<String, jkbase_proxy::WakeError> {
    // Quota + deployability gate on the BASE project: waking a DB VM (`{id}.db`, driven by the DB
    // reach seams) is gated on its owning project's quota + content (the DB VM has no project row
    // of its own), while `wake_project_inner` boots the rendered id. For an app VM base == id.
    let (base, role) = vm_identity::split_vm_id(project_id);
    {
        let plat = platform.lock().await;
        match plat
            .store
            .bandwidth_block(base, jkbase_control::auth::timestamp())
        {
            Ok(None) => {}
            // Any visitor reads this one, not only the project's owner.
            Ok(Some(_)) => {
                return Err(jkbase_proxy::WakeError::OverQuota(
                    "monthly bandwidth cap exceeded".to_string(),
                ));
            }
            Err(e) => return Err(jkbase_proxy::WakeError::Unavailable(e.to_string())),
        }
        // Authoritative gate: a registered project with no deployable artifacts can
        // never wake (cold-boot content + snapshot both gone). Persist NeedsRedeploy
        // and surface a clear "redeploy" rather than looping the proxy on the
        // transient "starting up" path. The boot reconcile marks these too; this also
        // catches a project whose artifacts go missing while the server is up.
        if vm_identity::runs_deployment(role)
            && !project_can_wake(&plat.data_dir, &plat.store, base)
        {
            if let Ok(Some(mut proj)) = plat.store.get_project(base)
                && proj.state != ProjectState::NeedsRedeploy
            {
                plat.mark_needs_redeploy(&mut proj);
                let _ = plat.store.remove_snapshot_meta(base);
            }
            return Err(jkbase_proxy::WakeError::Gone(
                "no deployable content — redeploy to bring it back".to_string(),
            ));
        }
        // Surface the WAKE_BACKOFF throttle as `RateLimited` (distinct from a transient
        // `Unavailable`) so a rate-cap read is legible in metrics and the L4 wake plane can
        // tell "throttled" from "boot failed" — the design's promote-the-bail delta (§3(c)).
        // `wake_project_inner` keeps its own backoff check as a TOCTOU backstop.
        if let Some(t) = plat.wake_failures.get(project_id)
            && t.elapsed() < WAKE_BACKOFF
        {
            return Err(jkbase_proxy::WakeError::RateLimited(format!(
                "project {project_id} recently failed to wake; retry shortly"
            )));
        }
    }
    wake_project_inner(project_id, platform, routing, domain_map, shipper)
        .await
        .map_err(|e| jkbase_proxy::WakeError::Unavailable(e.to_string()))
}

/// The wake seam for anything that then talks to the project's APP VM — HTTP/WebSocket routing
/// and L4 UDP ingress. Wakes the base project id as-is, so a `tier="dedicated"` project's app VM
/// comes up (never its sibling DB VM — the caller forwards tenant traffic to the returned IP).
pub(crate) fn app_wake_callback(
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    domain_map: DomainMap,
    shipper: Arc<LogShipper>,
) -> jkbase_proxy::WakeCallback {
    Arc::new(move |project_id: String| {
        let (platform, routing, domains, shipper) = (
            platform.clone(),
            routing.clone(),
            domain_map.clone(),
            shipper.clone(),
        );
        Box::pin(
            async move { wake_project(&project_id, platform, routing, domains, shipper).await },
        )
    })
}

/// The wake seam for the managed-DB reach plane (`jkbase-db` edge, app→DB host gateway): follows
/// [`wake_db_reach`] to the VM serving the DB. Never hand this to an app-traffic edge — for a
/// dedicated project it resolves the DB VM, and app traffic would then be forwarded there.
pub(crate) fn db_reach_wake_callback(
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    domain_map: DomainMap,
    shipper: Arc<LogShipper>,
) -> jkbase_proxy::DbWakeCallback {
    Arc::new(move |project_id: String| {
        let (platform, routing, domains, shipper) = (
            platform.clone(),
            routing.clone(),
            domain_map.clone(),
            shipper.clone(),
        );
        Box::pin(
            async move { wake_db_reach(&project_id, platform, routing, domains, shipper).await },
        )
    })
}

/// Wake the VM that serves a project's managed DB for the reach plane, and return its IP with the
/// splice secret it answers to, read AFTER the wake: waking a project without an allocation deploys
/// it, which rotates the secret, so one read before is refused (404). Resolves
/// the target via [`db_reach_target_vm`] — the sibling DB VM (`{id}.db`) when `tier="dedicated"`,
/// else the app VM — then delegates to [`wake_project`] (whose gates run on the base project). All
/// DB reach seams (external `:443` edge, app→DB gateway, console query/schema/status,
/// rewrite-covers, backup, restore) route through this, so a dedicated project is uniformly
/// followed to its DB VM, whose agent holds the same secret.
pub(crate) async fn wake_db_reach(
    project_id: &str,
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    domain_map: DomainMap,
    shipper: Arc<LogShipper>,
) -> std::result::Result<jkbase_proxy::DbReach, jkbase_proxy::WakeError> {
    let (target, store) = {
        let plat = platform.lock().await;
        let target = db_reach_target_vm(&plat.data_dir, project_id);
        // A dedicated DB with no lifecycle state, allocation or disk isn't provisioned: dropped
        // (`jkbase db drop`), or a first deploy hasn't reached `boot_db_vm` yet (its slot is
        // taken as the deploy starts). Only a deploy provisions it, so don't let every connect
        // re-drive a doomed no-allocation cold boot (`handle_deploy` of the `.db` id) under the
        // platform lock. Transient-shaped (503 + retry), as the first-deploy case resolves on its
        // own.
        if target != project_id
            && !plat.vm_states.contains_key(&target)
            && (matches!(plat.store.get_vm_allocation(&target), Ok(None))
                || plat.deploying.contains(project_id))
            && !plat.data_disk.exists(&target).await.unwrap_or(true)
        {
            return Err(jkbase_proxy::WakeError::Unavailable(format!(
                "the dedicated database of {project_id} isn't provisioned (dropped, or its deploy \
                 is still booting it) — redeploy if it doesn't come up"
            )));
        }
        (target, plat.store.clone())
    };
    let vm_ip = wake_project(&target, platform, routing, domain_map, shipper).await?;
    let splice_secret = store
        .get_db_splice_secret(project_id)
        .map_err(|e| jkbase_proxy::WakeError::Unavailable(format!("splice secret: {e:#}")))?
        .ok_or_else(|| {
            jkbase_proxy::WakeError::Gone(format!("{project_id} has no managed database deployed"))
        })?;
    Ok(jkbase_proxy::DbReach {
        vm_ip,
        splice_secret,
    })
}

/// Decide whether a hibernation snapshot can be restored **byte-correct**, or whether the wake
/// must fail OPEN to a clean cold boot from the current rootfs. Returns `(Some(hash)` to restore
/// against that immutable CAS blob | `None` to cold-boot, a `wake_outcome` label`)`.
///
/// A restore is viable iff the snapshot stamps the rootfs it actually ran (present + valid-hex,
/// its CAS blob still on disk) AND its deployment version still matches the project's current
/// version — which transitively guarantees the metadata image + erofs layers it bakes by fixed
/// path are the current, coherent set. Every other case (no snapshot, missing files, a legacy
/// unstamped record, a reaped/renamed rootfs blob, or version drift) cold-boots — never a brick.
pub(crate) fn snapshot_restore_decision(
    snap_meta: Option<&SnapshotMeta>,
    current_version: Option<u64>,
    cas_dir: &Path,
) -> (Option<String>, &'static str) {
    let Some(m) = snap_meta else {
        return (None, "coldboot_fresh");
    };
    if !(Path::new(&m.snapshot_path).exists() && Path::new(&m.mem_file_path).exists()) {
        return (None, "skipped_snapshot_files_missing");
    }
    match m.base_rootfs_hash.as_deref() {
        None => (None, "skipped_legacy_unstamped"),
        Some(h) if !rootfs_cas::is_sha256_hex(h) => (None, "skipped_bad_hash"),
        Some(h) if !rootfs_cas::blob_path(cas_dir, h).is_file() => {
            (None, "skipped_rootfs_blob_missing")
        }
        Some(_) if m.deployment_version != current_version => (None, "skipped_version_drift"),
        Some(h) => (Some(h.to_string()), "restored"),
    }
}

/// A request that isn't the wake's driver waits here for the route that the driver, or a deploy at
/// work on the project, publishes. It also fast-fails the moment neither is at work any more without
/// a route, i.e. the boot failed, instead of hanging the full 30s, so the proxy returns Retry-After
/// promptly and a fresh request re-drives a boot.
pub(crate) async fn wait_for_route(
    project_id: &str,
    platform: &Arc<Mutex<PlatformState>>,
    routing: &jkbase_proxy::RoutingTable,
) -> Result<String> {
    for _ in 0..150 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Both under the platform lock, under which a VM becomes `Running` and routed.
        let plat = platform.lock().await;
        if let Some(ip) = routing.read().await.get(&vm_key(project_id)) {
            return Ok(ip.clone());
        }
        if plat.vm_states.get(project_id) != Some(&VmLifecycle::Waking)
            && !plat.deploying.contains(project_id)
        {
            anyhow::bail!("wake of {project_id} did not complete; retry");
        }
    }
    anyhow::bail!("timed out waiting for {project_id} to wake");
}

#[cfg(test)]
#[path = "db_wake_onbox.rs"]
mod onbox;

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::SnapshotMeta;

    /// The fail-open routing at the heart of "redeploys never brick": every reason a snapshot
    /// can't be trusted must route to a cold boot (None), and only a fully-coherent snapshot
    /// (stamped+present rootfs blob + matching deployment version) restores.
    #[test]
    fn snapshot_restore_decision_fails_open_on_every_mismatch() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("jkbase-decision-{nanos}"));
        let cas = root.join("base-rootfs");
        std::fs::create_dir_all(&cas).unwrap();
        let snap = root.join("snapshot");
        let mem = root.join("mem");
        std::fs::write(&snap, b"s").unwrap();
        std::fs::write(&mem, b"m").unwrap();
        let good_hash = "a".repeat(64);
        std::fs::write(rootfs_cas::blob_path(&cas, &good_hash), b"rootfs").unwrap();

        let base = |hash: Option<String>, ver: Option<u64>| SnapshotMeta {
            project_id: "p".into(),
            snapshot_path: snap.to_string_lossy().into_owned(),
            mem_file_path: mem.to_string_lossy().into_owned(),
            created_at: 0,
            vcpu_count: 1,
            mem_size_mib: 1024,
            base_rootfs_hash: hash,
            deployment_version: ver,
        };

        // No snapshot at all → fresh cold boot.
        assert_eq!(
            snapshot_restore_decision(None, Some(3), &cas),
            (None, "coldboot_fresh")
        );
        // Fully coherent → restore against the stamped blob.
        let m = base(Some(good_hash.clone()), Some(3));
        assert_eq!(
            snapshot_restore_decision(Some(&m), Some(3), &cas),
            (Some(good_hash.clone()), "restored")
        );
        // Legacy unstamped → cold boot.
        let m = base(None, Some(3));
        assert_eq!(
            snapshot_restore_decision(Some(&m), Some(3), &cas).1,
            "skipped_legacy_unstamped"
        );
        // Stamped hash whose blob was reaped/never-placed → cold boot (this is the exact
        // self-healing path that saves a project from a GC over-deletion).
        let m = base(Some("b".repeat(64)), Some(3));
        assert_eq!(
            snapshot_restore_decision(Some(&m), Some(3), &cas).1,
            "skipped_rootfs_blob_missing"
        );
        // Non-hex stamp → cold boot (never trust it as a path component).
        let m = base(Some("../etc".to_string()), Some(3));
        assert_eq!(
            snapshot_restore_decision(Some(&m), Some(3), &cas).1,
            "skipped_bad_hash"
        );
        // Version drift (project redeployed since hibernate) → cold boot, so a stale metadata
        // image / secrets / layers can't be restored under the wrong version.
        let m = base(Some(good_hash.clone()), Some(2));
        assert_eq!(
            snapshot_restore_decision(Some(&m), Some(3), &cas).1,
            "skipped_version_drift"
        );
        // Snapshot files reaped out from under the record → cold boot.
        let m = base(Some(good_hash.clone()), Some(3));
        std::fs::remove_file(&snap).unwrap();
        assert_eq!(
            snapshot_restore_decision(Some(&m), Some(3), &cas).1,
            "skipped_snapshot_files_missing"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

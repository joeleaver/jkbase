//! Waking a project on demand: who may be woken, the proxy's two wake seams (app VM / DB reach
//! plane), and the restore-vs-cold-boot decision. The turn-taking is in [`crate::vm_ops`], the boot in
//! [`crate::wake_vm`].

use crate::boot::Planes;
use crate::boot_reconcile::project_can_wake;
use crate::log_shipper::LogShipper;
use crate::platform::PlatformState;
use crate::project_facts::db_reach_target_vm;
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_launch::Kind;
use crate::{mail_vm, rootfs_cas, vm_identity, vm_ops};
use jkbase_control::store::{ProjectState, SnapshotMeta};
use jkbase_proxy::{DomainMap, WakeError};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// How long after a failed wake to fast-fail subsequent wakes of the same project, so a broken
/// app (or hostile traffic at a doomed project) can't spin unbounded full boot attempts — each
/// of which bumps the data-disk lease epoch and spawns Firecracker(s). Short enough to keep the
/// self-healing "next request re-drives a boot" property.
pub(crate) const WAKE_BACKOFF: Duration = Duration::from_secs(5);

/// Whether VM `id` may be woken. Asked before queueing for its lock, and again after: a wake that
/// failed, a delete or a quota may have come meanwhile.
///
/// Refused by the block the metering loop writes before it hibernates a project over its bandwidth
/// cap, so a request racing that is refused too. Block and content are those of the BASE project: a
/// DB VM (`{id}.db`, driven by the DB reach seams) has no project row of its own.
pub(crate) fn may_wake(plat: &PlatformState, id: &str) -> std::result::Result<(), WakeError> {
    let (base, role) = vm_identity::split_vm_id(id);
    match plat
        .store
        .bandwidth_block(base, jkbase_control::auth::timestamp())
    {
        Ok(None) => {}
        // Any visitor reads this one, not only the project's owner.
        Ok(Some(_)) => {
            return Err(WakeError::OverQuota(
                "monthly bandwidth cap exceeded".to_string(),
            ));
        }
        Err(e) => return Err(WakeError::Unavailable(e.to_string())),
    }
    // Authoritative gate: a registered project with no deployable artifacts can
    // never wake (cold-boot content + snapshot both gone). Persist NeedsRedeploy
    // and surface a clear "redeploy" rather than looping the proxy on the
    // transient "starting up" path. The boot reconcile marks these too; this also
    // catches a project whose artifacts go missing while the server is up.
    if vm_identity::runs_deployment(role) && !project_can_wake(&plat.data_dir, &plat.store, base) {
        if let Ok(Some(proj)) = plat.store.get_project(base)
            && proj.state != ProjectState::NeedsRedeploy
        {
            plat.mark_needs_redeploy(&proj);
            let _ = plat.store.remove_snapshot_meta(base);
        }
        return Err(WakeError::Gone(
            "no deployable content — redeploy to bring it back".to_string(),
        ));
    }
    // `RateLimited`, distinct from a transient `Unavailable`, so that a throttled read is legible in
    // metrics and the L4 wake plane can tell "throttled" from "boot failed".
    if let Some(t) = plat.wake_failures.get(id)
        && t.elapsed() < WAKE_BACKOFF
    {
        return Err(WakeError::RateLimited(format!(
            "project {id} recently failed to wake; retry shortly"
        )));
    }
    match role {
        VmRole::App | VmRole::Db => Ok(()),
        VmRole::Mail => {
            mail_vm::may_run(plat, base).map_err(|e| WakeError::Unavailable(format!("{e:#}")))
        }
    }
}

/// The address of VM `project_id`, woken if it sleeps ([`crate::vm_ops::wake`]).
pub(crate) async fn wake_project(
    project_id: &str,
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    domain_map: DomainMap,
    shipper: Arc<LogShipper>,
) -> std::result::Result<String, WakeError> {
    let planes = Planes {
        platform,
        routing,
        domains: domain_map,
        shipper,
    };
    vm_ops::wake(planes, project_id).await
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
) -> std::result::Result<jkbase_proxy::DbReach, WakeError> {
    let (target, store) = {
        let plat = platform.lock().await;
        let target = db_reach_target_vm(&plat.data_dir, project_id);
        // A dedicated DB with no lifecycle state, allocation or disk isn't provisioned: dropped
        // (`jkbase db drop`), or a first deploy hasn't reached `boot_db_vm` yet (its slot is
        // taken as the deploy starts). Only a deploy provisions it, so don't let every connect
        // re-drive a doomed no-allocation cold boot of the `.db` id. Transient-shaped (503 +
        // retry), as the first-deploy case resolves on its own.
        if target != project_id
            && !plat.vm_states.contains_key(&target)
            && (matches!(plat.store.get_vm_allocation(&target), Ok(None))
                || plat.deploying.contains(project_id))
            && !plat.data_disk.exists(&target).await.unwrap_or(true)
        {
            return Err(WakeError::Unavailable(format!(
                "the dedicated database of {project_id} isn't provisioned (dropped, or its deploy \
                 is still booting it) — redeploy if it doesn't come up"
            )));
        }
        (target, plat.store.clone())
    };
    let vm_ip = wake_project(&target, platform, routing, domain_map, shipper).await?;
    let splice_secret = store
        .get_db_splice_secret(project_id)
        .map_err(|e| WakeError::Unavailable(format!("splice secret: {e:#}")))?
        .ok_or_else(|| WakeError::Gone(format!("{project_id} has no managed database deployed")))?;
    Ok(jkbase_proxy::DbReach {
        vm_ip,
        splice_secret,
    })
}

/// A snapshot that can be restored, and only so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Restore {
    /// Of the VM it was taken of.
    pub(crate) kind: Kind,
    /// Which rootfs that ran: an immutable CAS blob.
    pub(crate) rootfs_hash: String,
}

/// The rootfs stamp of a snapshot, and with it the kind of VM it was taken of. A snapshot names its
/// files as its VM saw them, so it can be restored in no other way. `None`: it has no stamp.
fn stamp_of(m: &SnapshotMeta) -> Option<(Kind, &str)> {
    match (&m.rootfs_hash_v2, split_vm_id(&m.project_id).1) {
        // Of an app's or a database's VM. An earlier release, which knows no such field, finds a record
        // without a stamp, and boots cold.
        (Some(hash), _) => Some((Kind::Current, hash)),
        (None, VmRole::App | VmRole::Db) => Some((Kind::Earlier, m.base_rootfs_hash.as_deref()?)),
        (None, VmRole::Mail) => Some((Kind::Current, m.base_rootfs_hash.as_deref()?)),
    }
}

/// Whether an earlier release took it, or it is of a VM that was started as that one did.
pub(crate) fn is_of_earlier_kind(m: &SnapshotMeta) -> bool {
    matches!(stamp_of(m), Some((Kind::Earlier, _)))
}

/// Decide whether a hibernation snapshot can be restored **byte-correct**, or whether the wake
/// must fail OPEN to a clean cold boot from the current rootfs. Returns `(Some` to restore it so
/// | `None` to cold-boot, a `wake_outcome` label`)`.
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
) -> (Option<Restore>, &'static str) {
    let Some(m) = snap_meta else {
        return (None, "coldboot_fresh");
    };
    if !(Path::new(&m.snapshot_path).exists() && Path::new(&m.mem_file_path).exists()) {
        return (None, "skipped_snapshot_files_missing");
    }
    match stamp_of(m) {
        None => (None, "skipped_legacy_unstamped"),
        Some((_, h)) if !rootfs_cas::is_sha256_hex(h) => (None, "skipped_bad_hash"),
        Some((_, h)) if !rootfs_cas::blob_path(cas_dir, h).is_file() => {
            (None, "skipped_rootfs_blob_missing")
        }
        Some(_) if m.deployment_version != current_version => (None, "skipped_version_drift"),
        Some((kind, h)) => {
            let rootfs_hash = h.to_string();
            (Some(Restore { kind, rootfs_hash }), "restored")
        }
    }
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
            rootfs_hash_v2: None,
            deployment_version: ver,
            unconfirmed: false,
        };

        // No snapshot at all → fresh cold boot.
        assert_eq!(
            snapshot_restore_decision(None, Some(3), &cas),
            (None, "coldboot_fresh")
        );
        // Fully coherent → restore against the stamped blob, as what it was taken of.
        let (good, other) = (Some(good_hash.clone()), Some("c".repeat(64)));
        for (id, base_hash, v2_hash, kind) in [
            ("p", &good, &None, Some(Kind::Earlier)),
            ("p", &None, &good, Some(Kind::Current)),
            ("p.db", &good, &None, Some(Kind::Earlier)),
            ("p.db", &None, &good, Some(Kind::Current)),
            ("p.mail", &good, &None, Some(Kind::Current)),
            // No release writes both. The newer counts, its blob or none.
            ("p", &other, &good, Some(Kind::Current)),
            ("p", &good, &other, None),
            ("p", &None, &None, None),
            ("p.mail", &None, &None, None),
        ] {
            let m = SnapshotMeta {
                project_id: id.into(),
                rootfs_hash_v2: v2_hash.clone(),
                ..base(base_hash.clone(), Some(3))
            };
            let (restore, outcome) = snapshot_restore_decision(Some(&m), Some(3), &cas);
            let want = kind.map(|kind| Restore {
                kind,
                rootfs_hash: good_hash.clone(),
            });
            assert_eq!(restore, want, "{id}, {base_hash:?}, {v2_hash:?}");
            assert_eq!(outcome == "restored", kind.is_some());
        }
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

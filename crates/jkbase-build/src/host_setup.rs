//! Boot-time host setup for builds: stage the kernel, provision the build cgroup, and
//! reconcile build records + workspaces a crash or restart left behind.

use super::now;
use anyhow::{Context, Result};
use jkbase_control::store::BuildPhase;
use std::path::Path;
use tracing::{info, warn};

/// Boot-time reconciliation: nothing is in-flight at startup, so fail any build
/// record left Queued/Building by a previous crash/restart (otherwise it shows
/// "building" forever and the CLI poll loop never terminates), and reap orphaned
/// build workspaces + staging dirs that a crash left behind. The build VMs
/// themselves are killed earlier in boot by `build_reaper::reap_orphan_builds`.
pub fn reconcile_on_boot(store: &jkbase_control::store::Store, data_dir: &Path, deploy_dir: &Path) {
    use jkbase_control::store::BuildRecord;
    if let Ok(projects) = store.list_projects() {
        for p in projects {
            if let Ok(builds) = store.list_builds(&p.id) {
                for b in builds {
                    if matches!(b.phase, BuildPhase::Queued | BuildPhase::Building) {
                        let failed = BuildRecord {
                            phase: BuildPhase::Failed,
                            error: Some("server restarted during build".to_string()),
                            updated_at: now(),
                            ..b
                        };
                        if let Err(e) = store.save_build(&failed) {
                            warn!(project = %p.id, build = failed.build_id, error = %e,
                                  "failed to fail stale build record on boot");
                        }
                    }
                }
            }
            // Reap this project's stale staging dirs (`.staging-deploy`/`.staging-build-*`).
            if let Ok(entries) = std::fs::read_dir(deploy_dir.join(&p.id)) {
                for e in entries.flatten() {
                    if e.file_name().to_string_lossy().starts_with(".staging") {
                        let _ = std::fs::remove_dir_all(e.path());
                    }
                }
            }
        }
    }
    // Nothing is in-flight at boot, so every build workspace is an orphan.
    let _ = std::fs::remove_dir_all(data_dir.join("builds"));
}

/// Stage the kernel onto the data-dir filesystem as a world-readable (0o444)
/// copy, so each build VM can hard-link it into its jail (same-fs requirement).
pub fn stage_kernel(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst)
        .with_context(|| format!("stage build kernel {} -> {}", src.display(), dst.display()))?;
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(dst)?.permissions();
    perms.set_mode(0o444);
    std::fs::set_permissions(dst, perms)?;
    Ok(())
}

/// Best-effort provisioning of the parent build cgroup with pids/memory/cpu
/// controllers delegated — required for the jailer to apply per-build cgroup-v2
/// limits. Needs root (cgroup-v2 delegation); logs and continues on failure so a
/// non-root dev run still boots (builds just won't be runnable until provisioned,
/// reboot-surviving, by ops — a separate B0 card).
pub fn provision_cgroup(cgroup_mount: &Path, parent: &str) {
    let want = "+cpu +memory +pids";
    let root_sc = cgroup_mount.join("cgroup.subtree_control");
    if let Err(e) = std::fs::write(&root_sc, want) {
        warn!(error = %e, path = %root_sc.display(),
              "could not enable cgroup controllers at root; build VMs need root");
        return;
    }
    let parent_dir = cgroup_mount.join(parent);
    if let Err(e) = std::fs::create_dir_all(&parent_dir) {
        warn!(error = %e, path = %parent_dir.display(), "could not create build parent cgroup");
        return;
    }
    let parent_sc = parent_dir.join("cgroup.subtree_control");
    if let Err(e) = std::fs::write(&parent_sc, want) {
        warn!(error = %e, path = %parent_sc.display(),
              "could not delegate controllers to build parent cgroup");
        return;
    }
    info!(parent = %parent_dir.display(), "build cgroup provisioned");
}

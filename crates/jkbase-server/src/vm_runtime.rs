//! Steps shared by every path that commits a VM to Running (deploy, wake, adoption) or reaps one:
//! the re-adoption handoff record, the bounded start, and when a process is gone.

use crate::adoption::proc_starttime;
use crate::vm_launch::Launcher;
use crate::{handoff, vm_identity};
use jkbase_control::store::VmAllocation;
use jkbase_orch::vm::VmInstance;
use std::path::Path;
use std::time::Duration;
use tracing::warn;

/// Write the per-VM re-adoption record at commit-to-Running (deploy + wake). `fc_pid` +
/// `fc_starttime` are captured from the SAME `/proc` read so the pid is pinned to one
/// incarnation. Best-effort: if `fc_pid` is unknown (FC already exited) or the write fails, we
/// skip — the only consequence is that this VM cold-boots on the next restart (the prior
/// behavior), never a correctness hazard. See [`handoff`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_handoff_record(
    runtime_dir: &Path,
    project_id: &str,
    fc_pid: Option<u32>,
    alloc: &VmAllocation,
    loop_dev: Option<String>,
    lease_epoch: Option<u64>,
    base_rootfs_hash: String,
    deployment_version: Option<u64>,
) {
    let Some(pid) = fc_pid else {
        warn!(project = %project_id, "no FC pid at commit; skipping re-adoption handoff");
        return;
    };
    let Some(st) = proc_starttime(pid) else {
        warn!(project = %project_id, %pid, "FC pid gone at commit; skipping re-adoption handoff");
        return;
    };
    let rec = handoff::HandoffRecord {
        schema_version: handoff::SCHEMA_VERSION,
        project_id: project_id.to_string(),
        // `project_id` here is the RENDERED vm id (bare for App, `{id}.db` for a DB VM), so the
        // role is implied by its suffix — App today, Db once the dedicated-DB boot writes its own.
        role: vm_identity::split_vm_id(project_id).1,
        fc_pid: pid,
        fc_starttime: st,
        ip: alloc.ip.clone(),
        tap: alloc.tap_device.clone(),
        mac: alloc.mac.clone(),
        loop_dev,
        lease_epoch,
        base_rootfs_hash,
        deployment_version,
    };
    if let Err(e) = handoff::write(runtime_dir, project_id, &rec) {
        warn!(project = %project_id, error = %e,
            "failed to write re-adoption handoff (VM will cold-boot on next restart)");
    }
}

/// How long a Firecracker may take to be set up and started, or to load a snapshot. Its API has no bound
/// of its own, and the caller holds the VM's lock.
const START_WAIT: Duration = Duration::from_secs(60);

/// Bound `start`, the start or restore of `id`'s Firecracker. One that failed is dead on return, as far
/// as it can be confirmed: dropping it kills it without waiting, and the caller lets go of its disk.
pub(crate) async fn started(
    launcher: &Launcher,
    id: &str,
    start: impl Future<Output = anyhow::Result<VmInstance>>,
) -> anyhow::Result<VmInstance> {
    let e = match tokio::time::timeout(START_WAIT, start).await {
        Ok(Ok(vm)) => return Ok(vm),
        Ok(Err(e)) => e,
        Err(_) => anyhow::anyhow!("Firecracker didn't start within {START_WAIT:?}"),
    };
    if let Err(alive) = launcher.reap(id).await {
        return Err(e.context(alive));
    }
    Err(e)
}

/// Whether process `pid` has exited: it is gone, or a zombie with no other thread left. (A zombie
/// main thread alone doesn't say so: the others may still have the process's files open.) `proc` is
/// `/proc`, except in tests.
pub(crate) fn exited(proc: &Path, pid: u32) -> bool {
    let dir = proc.join(pid.to_string());
    let Ok(stat) = std::fs::read_to_string(dir.join("stat")) else {
        return true;
    };
    let zombie = stat
        .rsplit_once(')')
        .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'));
    zombie && std::fs::read_dir(dir.join("task")).map_or(true, |t| t.count() <= 1)
}

#[cfg(test)]
mod tests {
    use super::exited;
    use std::path::Path;

    /// Files, not a child process: a fork here would for a moment hold the lock files that other
    /// tests of this binary take and release.
    #[test]
    fn exited_means_no_thread_is_left() {
        assert!(!exited(Path::new("/proc"), std::process::id()));
        let proc = tempfile::tempdir().unwrap();
        let dir = proc.path().join("7");
        let state =
            |s: &str| std::fs::write(dir.join("stat"), format!("7 (a) Z) {s} 1 7")).unwrap();
        for tid in ["7", "8"] {
            std::fs::create_dir_all(dir.join("task").join(tid)).unwrap();
        }
        state("S");
        assert!(!exited(proc.path(), 7));
        state("Z");
        assert!(!exited(proc.path(), 7), "a thread still has the files open");
        std::fs::remove_dir(dir.join("task/8")).unwrap();
        assert!(exited(proc.path(), 7));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(exited(proc.path(), 7));
    }
}

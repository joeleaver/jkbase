//! Steps shared by every path that commits a VM to Running (deploy, wake, adoption) or reaps one:
//! the re-adoption handoff record, the fast-path route registration, and the per-project FC reaper.

use crate::adoption::proc_starttime;
use crate::{handoff, vm_identity};
use jkbase_control::store::{DomainRecord, VmAllocation};
use jkbase_orch::vm::VmInstance;
use jkbase_proxy::{DomainMap, DomainTarget};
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

/// Point all of a project's Active hosts at its VM IP (fast-path routes) and
/// ensure the shared domain map reflects them. `routes` is keyed by host-key.
pub(crate) async fn register_active_routes(
    routing: &jkbase_proxy::RoutingTable,
    domain_map: &DomainMap,
    active_domains: &[DomainRecord],
    project_id: &str,
    ip: &str,
) {
    let mut table = routing.write().await;
    let mut map = domain_map.write().await;
    // The primary label always routes, even if its DomainRecord predates the registry.
    table.insert(project_id.to_string(), ip.to_string());
    map.entry(project_id.to_string())
        .or_insert_with(|| DomainTarget {
            project_id: project_id.to_string(),
            site: None,
            acme_delegation: None,
        });
    for d in active_domains {
        table.insert(d.host.clone(), ip.to_string());
        map.insert(d.host.clone(), d.target());
    }
}

/// How long a Firecracker may take to be set up and started, or to load a snapshot. Its API has no bound
/// of its own, and the caller holds the VM's lock.
const START_WAIT: Duration = Duration::from_secs(60);

/// Bound `start`, the start or restore of `id`'s Firecracker. One that failed is dead on return, as far
/// as it can be confirmed: dropping it kills it without waiting, and the caller lets go of its disk.
pub(crate) async fn started(
    id: &str,
    start: impl Future<Output = anyhow::Result<VmInstance>>,
) -> anyhow::Result<VmInstance> {
    let e = match tokio::time::timeout(START_WAIT, start).await {
        Ok(Ok(vm)) => return Ok(vm),
        Ok(Err(e)) => e,
        Err(_) => anyhow::anyhow!("Firecracker didn't start within {START_WAIT:?}"),
    };
    if let Err(alive) = reap_firecracker(id).await {
        return Err(e.context(alive));
    }
    Err(e)
}

/// Kill any Firecracker process still running for `project_id` and confirm it is gone. `Err`
/// if `pkill` itself failed (bad pattern, no permission) or a matching process survived the
/// wait — a caller about to free the VM's disk or IP must not treat the VM as dead then.
pub(crate) async fn reap_firecracker(project_id: &str) -> Result<(), String> {
    // Anchor to the EXACT api-sock path segment (/<id>/firecracker.sock), not an unanchored
    // `firecracker.*<id>` substring of the whole cmdline: project ids are user-chosen slugs
    // ([a-z0-9-]), and every FC cmdline carries `--api-sock .../run/<id>/firecracker.sock`, so
    // a short id like `a` matched as a substring would SIGKILL every tenant's FC host-wide
    // (cross-tenant kill). `<id>` is a single path segment bounded by `/`, so `/a/` never
    // matches `/ab/`. A rendered DB VM id (`{id}.db`) carries a `.` — itself an ERE
    // metacharacter — so `fc_sock_pkill_pattern` escapes every `.` in the id (else `foo.db`
    // would match `/fooadb/…` and cross-tenant-kill project `fooadb`).
    let pattern = vm_identity::fc_sock_pkill_pattern(project_id);
    // Gone means that its files are closed. An exiting process loses its command line first, so
    // note the pids, and wait for those as well.
    let listed = tokio::process::Command::new("pgrep")
        .args(["-f", &pattern])
        .output()
        .await
        .map_err(|e| format!("pgrep: {e}"))?;
    let pids: Vec<u32> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect();
    let status = tokio::process::Command::new("pkill")
        .args(["-KILL", "-f", &pattern])
        .status()
        .await
        .map_err(|e| format!("pkill: {e}"))?;
    // 0 = signalled, 1 = nothing matched; anything else is pkill's own failure.
    if !matches!(status.code(), Some(0) | Some(1)) {
        return Err(format!("pkill exited with {status}"));
    }
    // SIGKILL is asynchronous: wait (bounded) until no matching process remains.
    for _ in 0..50 {
        let alive = tokio::process::Command::new("pgrep")
            .args(["-f", &pattern])
            .stdout(std::process::Stdio::null())
            .status()
            .await
            .map_err(|e| format!("pgrep: {e}"))?;
        match alive.code() {
            Some(1) if pids.iter().all(|p| exited(Path::new("/proc"), *p)) => return Ok(()),
            Some(0 | 1) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            _ => return Err(format!("pgrep exited with {alive}")),
        }
    }
    Err(format!("a Firecracker for {project_id} survived SIGKILL"))
}

/// Whether process `pid` has exited: it is gone, or a zombie with no other thread left. (A zombie
/// main thread alone doesn't say so: the others may still have the process's files open.) `proc` is
/// `/proc`, except in tests.
fn exited(proc: &Path, pid: u32) -> bool {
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

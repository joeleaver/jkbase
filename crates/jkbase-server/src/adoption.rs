//! VM re-adoption (zero-bounce §6b): at a server's start, every VM that outlived the last one is taken
//! over if it is allowed to run and provably ours (fresh disk fence, no detach, rebuilt routing), and
//! ended otherwise. All roles and both kinds ([`crate::vm_launch::Kind`]) come through here, side by side.
//!
//! What is found says only which VMs to look at. Which process is the VM is in the host's own record of
//! it, so one that merely calls itself a VM costs that VM nothing.

use crate::agent_client::{agent_answers, agent_protocol_version};
use crate::ha_lease::DISK_LEASE_TTL;
use crate::handoff::{self, HandoffRecord};
use crate::platform::{PlatformState, VmLifecycle};
use crate::routes::register_routes;
use crate::tap::{assert_mail_fence, pin_survivor};
use crate::vm_end::{cut_off, end_vm};
use crate::vm_identity::{self, VmRole, split_vm_id, vm_id};
use crate::vm_launch::{Launcher, earlier};
use crate::vm_lock::VmGuard;
use crate::{mail_vm, rootfs_cas};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::future::join_all;
use jkbase_common::{AGENT_PROTOCOL_VERSION, vm_paths};
use jkbase_control::store::Store;
use jkbase_orch::vm::FcProcess;
use jkbase_proxy::DomainMap;
use jkbase_substrate::SubstrateError;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tracing::{error, info, warn};

/// What a server's start gives those it ends, together. Only one that hangs takes longer, and is
/// seen to beside everything else.
const REAP_PATIENCE: Duration = Duration::from_secs(5);

/// Process start time (jiffies since boot) from field 22 of `/proc/<pid>/stat`, or `None` if
/// gone/unparseable. (Mirrors the substrate/orch helpers; main can't reach those privates.)
pub(crate) fn proc_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse().ok()
}

/// True iff `pid` is alive AND still the same incarnation as `starttime` (PID-reuse-proof).
pub(crate) fn proc_alive_at(pid: u32, starttime: u64) -> bool {
    matches!(proc_starttime(pid), Some(st) if st == starttime)
}

/// Peer pid listening on a Firecracker api-sock, via `SO_PEERCRED`. Binds the socket-liveness
/// probe to a SPECIFIC pid at re-adoption time: the survivor's api-sock must be answered by
/// exactly `fc_pid` — not an unrelated process that bound the path, nor a recycled pid. `None`
/// if the socket is absent/unconnectable or the credential read fails (fail-closed).
pub(crate) fn socket_peer_pid(socket_path: &Path) -> Option<u32> {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    let stream = UnixStream::connect(socket_path).ok()?;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred/len are sized to ucred; getsockopt writes at most `len` bytes into cred.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc != 0 || cred.pid <= 0 {
        return None;
    }
    Some(cred.pid as u32)
}

enum Outcome {
    Adopted,
    /// A second live `jkbase-server` legitimately holds the disk (`LeaseHeld`): we refuse this project
    /// and leave the survivor UNTOUCHED (never kill a live peer's VM). Single-host: a misconfiguration
    /// for an operator to resolve; we don't abort the whole startup over it.
    PeerOwned,
}

/// Runs ONCE at startup, AFTER `PlatformState` is built and BEFORE the proxy binds, a slot is freed or
/// any wake-capable loop (scheduler/idle/wake) runs.
pub(crate) async fn adopt_or_reap(
    platform: &Arc<Mutex<PlatformState>>,
    routing: &jkbase_proxy::RoutingTable,
    domain_map: &DomainMap,
) {
    let (launcher, runtime_dir, store) = {
        let plat = platform.lock().await;
        let run = plat.data_dir.join("run");
        (Launcher::of(&plat), run, plat.store.clone())
    };
    let mut vms = Vec::new();
    for id in left_over(&launcher, &runtime_dir, &store).await {
        match platform.lock().await.vm_locks.try_lock(&id) {
            Some(vm) => vms.push(vm),
            None => error!(vm = %id, "VM busy at the server's start; left to whoever has it"),
        }
    }
    if vms.is_empty() {
        return;
    }
    info!(
        count = vms.len(),
        "VM re-adoption: examining what the last server left"
    );
    // A guest that is gone is asked for seconds: all at once.
    let examined = join_all(vms.into_iter().map(async |vm| {
        let rec = examine(platform, vm.id()).await;
        (vm, rec)
    }));
    let (mut adopted, mut skipped, mut ended) = (0usize, 0usize, JoinSet::new());
    for (vm, rec) in examined.await {
        let outcome = match rec {
            Ok(rec) => finish_adoption(platform, routing, domain_map, vm.id(), rec).await,
            Err(e) => Err(e),
        };
        match outcome {
            Ok(Outcome::Adopted) => adopted += 1,
            Ok(Outcome::PeerOwned) => skipped += 1,
            Err(e) => {
                warn!(vm = %vm.id(), why = %format!("{e:#}"), "VM not re-adopted; ending it, the next one boots cold");
                let platform = platform.clone();
                ended.spawn(async move { end(&platform, vm).await });
            }
        }
    }
    info!(
        adopted,
        ended = ended.len(),
        skipped,
        "VM re-adoption complete"
    );
    let all = async { while ended.join_next().await.is_some() {} };
    if tokio::time::timeout(REAP_PATIENCE, all).await.is_err() {
        warn!("a VM of the last server doesn't die; the start goes on");
        ended.detach_all();
    }
}

/// The VMs something is left of, of either kind: by their jails, and by the command lines.
async fn left_over(launcher: &Launcher, runtime_dir: &Path, store: &Store) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for role in VmRole::ALL {
        match launcher.jails(*role) {
            Ok(projects) => ids.extend(projects.iter().map(|p| vm_id(p, *role))),
            // Each wake reaps before it boots, and an orphan's slot isn't freed before a reap.
            // Till then one that survived must reach nothing: no record says it may run.
            Err(e) => {
                error!(?role, error = %e, "jails can't be listed; all VMs of the role are cut off");
                cut_off_all(store, *role).await;
            }
        }
    }
    for (pid, sock) in rootfs_cas::list_runtime_firecrackers(runtime_dir) {
        // One that can't be told is looked at, and then neither adopted nor taken for gone.
        if !earlier::is_one(Path::new("/proc"), pid).unwrap_or(true) {
            warn!(pid, "a process that calls itself a VM isn't one");
            continue;
        }
        let id = sock.parent().and_then(|p| p.file_name());
        ids.extend(id.map(|id| id.to_string_lossy().into_owned()));
    }
    ids
}

/// Every VM of `role` with a slot on record.
async fn cut_off_all(store: &Store, role: VmRole) {
    let slots = match store.list_vm_allocations() {
        Ok(slots) => slots,
        Err(e) => return error!(error = %e, "nor can their slots; such VMs may be running"),
    };
    for slot in slots {
        if split_vm_id(&slot.project_id).1 == role {
            cut_off(store, &slot.project_id).await;
        }
    }
}

/// End the one `vm` is the lock of.
async fn end(platform: &Mutex<PlatformState>, vm: VmGuard) {
    let id = vm.id();
    note_recorded(platform, id).await;
    let ended = match split_vm_id(id).1 {
        VmRole::App | VmRole::Db => end_vm(platform, &vm, None).await,
        VmRole::Mail => mail_vm::down(platform, &vm).await,
    };
    if let Err(e) = ended {
        error!(vm = %id, error = %format!("{e:#}"), "a VM of the last server isn't over");
    }
}

/// The process on record, if it still is the VM's, is one whose death has to be proven, whatever its
/// command line says by now.
async fn note_recorded(platform: &Mutex<PlatformState>, id: &str) {
    let mut plat = platform.lock().await;
    let Some(rec) = handoff::read_strict(&vm_paths::run(&plat.data_dir, id), id) else {
        return;
    };
    let fc = FcProcess {
        pid: rec.fc_pid,
        starttime: rec.fc_starttime,
    };
    let is_its = matches!(Launcher::of(&plat).kind_of(id, fc.pid), Ok(Some(_)));
    if is_its && proc_alive_at(fc.pid, fc.starttime) {
        plat.fc_stopping.insert(id.to_string(), fc);
    }
}

/// Everything that must hold before a survivor counts as this project's running VM, and its record. What
/// it runs as, [`Launcher::adopt`] checks after this.
async fn examine(platform: &Mutex<PlatformState>, id: &str) -> Result<HandoffRecord> {
    let (project, role) = split_vm_id(id);
    let (rec, slot) = {
        let plat = platform.lock().await;
        match role {
            VmRole::App | VmRole::Db => {}
            VmRole::Mail => mail_vm::may_run(&plat, project)?,
        }
        // None: a crash between spawn and record, or a VM that was being stopped.
        let rec = handoff::read_strict(&vm_paths::run(&plat.data_dir, id), id)
            .context("no valid record of it")?;
        (rec, plat.store.get_vm_allocation(id)?)
    };
    let slot = slot.context("it has no slot")?;
    ensure!(
        (&slot.tap_device, &slot.ip) == (&rec.tap, &rec.ip),
        "its slot is another one now"
    );
    ensure!(
        proc_alive_at(rec.fc_pid, rec.fc_starttime),
        "its process is gone"
    );
    match role {
        VmRole::App | VmRole::Db => pin_survivor(&rec.tap).await.context("its MAC's pin")?,
        VmRole::Mail => drop(assert_mail_fence(&rec.tap).await.context("its fence")?),
    }
    // The AGENT, not the API socket, which a *paused* Firecracker still answers.
    ensure!(agent_answers(&rec.ip).await, "its agent doesn't answer");
    let version = agent_protocol_version(&rec.ip).await;
    let speaks_ours = match role {
        // An agent without the header is older than it, and compatible.
        VmRole::App | VmRole::Db => version.is_none_or(|v| v == AGENT_PROTOCOL_VERSION),
        VmRole::Mail => version == Some(AGENT_PROTOCOL_VERSION),
    };
    ensure!(speaks_ours, "its agent is of another version");
    Ok(rec)
}

/// Re-fence + commit a VERIFIED survivor. `Err`: it is to be ended, and a disk token it still has is in
/// `disk_tokens`.
async fn finish_adoption(
    platform: &Arc<Mutex<PlatformState>>,
    routing: &jkbase_proxy::RoutingTable,
    domain_map: &DomainMap,
    id: &str,
    mut rec: HandoffRecord,
) -> Result<Outcome> {
    let (launcher, runtime_dir, data_disk, lease, host_id) = {
        let plat = platform.lock().await;
        (
            Launcher::of(&plat),
            vm_paths::run(&plat.data_dir, id),
            plat.data_disk.clone(),
            plat.lease.clone(),
            plat.host_id.clone(),
        )
    };
    let fc_pid = rec.fc_pid;
    let vm = launcher.adopt(id, &rec.tap, fc_pid, rec.fc_starttime)?;
    // (3) Re-fence the data disk WITHOUT detaching — only for projects that have one. The old
    // process's flock released on its exit, so acquire wins at a fresh (higher) epoch.
    let token = if let Some(recorded) = rec.loop_dev.clone() {
        let loop_dev = crate::disk_recovery::loop_of(data_disk.as_ref(), id, fc_pid, &recorded);
        rec.loop_dev = Some(loop_dev.clone());
        let token = match lease.acquire(id, &host_id, DISK_LEASE_TTL).await {
            Ok(t) => t,
            Err(SubstrateError::LeaseHeld { .. }) => {
                // §5.1: a second live server owns the disk. Do NOT adopt and do NOT kill the
                // survivor — refuse this project loudly and move on (never one instance "fixing"
                // a misconfig by SIGKILLing the other's tenant VM).
                error!(project = %id,
                    "re-adoption: data-disk lease is HELD by another live jkbase-server — refusing \
                     this project and leaving its VM untouched (resolve the duplicate server)");
                return Ok(Outcome::PeerOwned);
            }
            Err(e) => return Err(anyhow!(e).context("the lease on its disk")),
        };
        // adopt_writer re-pins the holder at the fresh epoch + verified writer, fail-closed
        // (fresh kernel loop-backing read + fc_pid fd proof + starttime pin). On ANY doubt,
        // RELEASE the freshly-acquired lease FIRST (else the cold-boot's own acquire would hit
        // LeaseHeld against this very process — the §5.3 self-deadlock), then reap → cold-boot.
        if let Err(e) = data_disk
            .adopt_writer(id, &token, &loop_dev, fc_pid, rec.fc_starttime)
            .await
        {
            let _ = lease.release(&token).await;
            return Err(anyhow!(e).context("its disk"));
        }
        Some(token)
    } else {
        None // diskless project: no lease, no disk_tokens entry (mirrors the deploy/wake path)
    };

    // (4) Commit under the platform lock. Re-validate the project still exists (a delete could
    // have landed via the control API).
    let (base_pid, vm_role) = split_vm_id(id);
    let over_quota;
    let generation;
    {
        let mut plat = platform.lock().await;
        if let Some(token) = &token {
            plat.disk_tokens.insert(id.to_string(), token.clone());
        }
        // A survivor's rendered id may be a DB VM (`{base}.db`): its BASE project is what every
        // store/quota/domain read is about (the DB VM has no project row of its own). Per-VM state
        // (maps, lease, disk) stays keyed by the rendered `id`.
        if plat.store.get_project(base_pid).ok().flatten().is_none() {
            bail!("its project was deleted");
        }
        over_quota = plat
            .store
            .bandwidth_block(base_pid, jkbase_control::auth::timestamp())
            .is_ok_and(|block| block.is_some());
        plat.vms.insert(id.to_string(), vm);
        plat.vm_states.insert(id.to_string(), VmLifecycle::Running);
        plat.vm_incarnations.commit(id);
        plat.vm_rootfs_hashes
            .insert(id.to_string(), rec.base_rootfs_hash.clone());
        plat.wake_failures.remove(id);
        generation = plat.store.project_generation(base_pid).ok().flatten();
    }

    // Rewrite the handoff with the refreshed lease epoch so run/<id>/handoff.json stays
    // consistent with disk_tokens (pid/starttime unchanged — same FC; loop_dev is the loop found above).
    let mut rec2 = rec;
    rec2.lease_epoch = token.as_ref().map(|t| t.epoch);
    let _ = handoff::write(&runtime_dir, id, &rec2);

    // (5) Route — UNLESS its role is never proxy-routed (a DB VM; reached host-mediated) or the
    // project is over quota (§10): then leave it unrouted so it isn't served; the next
    // metering tick puts it to sleep, if the project still is, and a request is refused by wake_project's quota gate.
    if !vm_identity::proxy_routed(vm_role) {
        info!(project = %id, role = ?vm_role, "re-adoption: host-mediated survivor; not registering routes");
    } else if over_quota {
        warn!(project = %id, "re-adoption: adopted an OVER-QUOTA survivor; not registering routes");
    } else {
        let (plat, generation) = (platform.lock().await, generation.as_deref());
        let routed = register_routes(&plat, routing, domain_map, id, generation, &rec2.ip).await;
        if let Err(e) = routed {
            warn!(project = %id, error = %e, "re-adoption: not routed; the next request routes it");
        }
    }
    info!(project = %id, %fc_pid, ip = %rec2.ip, "VM re-adopted (no bounce)");
    Ok(Outcome::Adopted)
}

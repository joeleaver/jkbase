//! The data-disk write-boundary self-fence: renews every held disk lease, and stops this host's VM for
//! any project whose lease it loses, before a survivor can attach.

use crate::data_disk::release_data_disk;
use crate::ha_lease::{
    DISK_FENCE_DEADLINE, DISK_LEASE_TTL, DISK_RENEW_INTERVAL, FenceDecision, RENEW_RPC_TIMEOUT,
    evaluate_renew,
};
use crate::handoff;
use crate::mail_vm;
use crate::platform::{PlatformState, VmLifecycle};
use crate::routes::drop_routes;
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_lock::VmGuard;
use crate::vm_retire::{release_hold, take_handle};
use crate::vm_runtime::reap_firecracker;
use jkbase_common::vm_paths;
use jkbase_orch::vm::VmInstance;
use jkbase_substrate::{FenceToken, Lease, SubstrateError};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;
use tracing::warn;

/// HA P2 — the data-disk write-boundary self-fence: the split-brain safety core.
///
/// Periodically re-asserts (renews) every data-disk lease this host holds. A renewal
/// failure means the lease was lost — superseded by a survivor the leader reassigned
/// this project to, or expired under a network partition. The host then **self-fences**:
/// it kills its Firecracker process (stopping all writes) BEFORE the survivor attaches,
/// then detaches the disk. Combined with the restore-path fence (the survivor's
/// `attach_rwo` fails closed while a prior writer is provably alive), this guarantees a
/// data disk is never written by two hosts at once.
///
/// Inert on a single node: the node-local FlockLease renew always succeeds while this
/// process holds the lock, so the fence never trips. Cross-host correctness rides a
/// distributed lease (EtcdLease) and is exercised by the split-brain test harness.
pub(crate) async fn disk_fence_loop(
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    lease: Arc<dyn Lease>,
) {
    let mut fence = DiskFence::new(platform, routing, lease);
    loop {
        tokio::time::sleep(DISK_RENEW_INTERVAL).await;
        fence.tick().await;
    }
}

struct DiskFence {
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    lease: Arc<dyn Lease>,
    /// Per-project time of last SUCCESSFUL renew — the clock the etcd lease TTL also runs
    /// on. A disk self-fences once its last success ages past DISK_FENCE_DEADLINE; a genuine
    /// supersession (Fenced) self-fences immediately.
    last_success: HashMap<String, Instant>,
    /// Killed while another operation had the VM, and to be cleaned up if that doesn't. Kept here,
    /// as the backend may renew a lost lease again, and then nothing else tells of the dead VM.
    killed: HashMap<String, FenceToken>,
}

impl DiskFence {
    fn new(
        platform: Arc<Mutex<PlatformState>>,
        routing: jkbase_proxy::RoutingTable,
        lease: Arc<dyn Lease>,
    ) -> Self {
        DiskFence {
            platform,
            routing,
            lease,
            last_success: HashMap::new(),
            killed: HashMap::new(),
        }
    }

    async fn fence(&mut self, project: String, token: FenceToken) {
        let fenced = self_fence_project(&self.platform, &self.routing, &project, &token).await;
        if fenced == Fenced::KilledOnly {
            self.killed.insert(project, token);
        }
    }

    async fn tick(&mut self) {
        for (project, token) in std::mem::take(&mut self.killed) {
            self.fence(project, token).await;
        }
        // Snapshot the held tokens, then renew OFF the platform lock — a slow or
        // unreachable lease backend must never block the whole platform.
        let held: Vec<(String, FenceToken)> = {
            let plat = self.platform.lock().await;
            // Those of sleeping disks that are being copied too.
            let copies = plat.data_disk.all_copies();
            let copied: Vec<_> = copies.iter().flat_map(|c| c.leases()).collect();
            plat.disk_tokens
                .iter()
                .filter(|(k, _)| !self.killed.contains_key(*k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .chain(copied)
                .collect()
        };
        let still_held: HashSet<String> = held.iter().map(|(p, _)| p.clone()).collect();
        // Seed last-success for freshly-acquired disks (just fenced + attached).
        for (project, _) in &held {
            self.last_success
                .entry(project.clone())
                .or_insert_with(Instant::now);
        }
        // Renew every held disk CONCURRENTLY, each bounded by RENEW_RPC_TIMEOUT, so one
        // slow/hung disk never delays another's self-fence (the serialization the review
        // flagged) — and a blackhole partition becomes a prompt transient error.
        let mut set = tokio::task::JoinSet::new();
        for (project, token) in held {
            let lease = self.lease.clone();
            set.spawn(async move {
                let r = match tokio::time::timeout(
                    RENEW_RPC_TIMEOUT,
                    lease.renew(&token, DISK_LEASE_TTL),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => Err(SubstrateError::Backend("disk lease renew timed out".into())),
                };
                (project, token, r)
            });
        }
        while let Some(joined) = set.join_next().await {
            let (project, token, result) = match joined {
                Ok(tuple) => tuple,
                Err(_) => continue, // a renew task panicked; next tick retries
            };
            let since = self
                .last_success
                .get(&project)
                .copied()
                .unwrap_or_else(Instant::now);
            match evaluate_renew(&result, since, Instant::now(), DISK_FENCE_DEADLINE) {
                FenceDecision::Hold => {
                    self.last_success.insert(project, Instant::now());
                }
                FenceDecision::KeepWaiting => {
                    if let Err(e) = &result {
                        warn!(project = %project, scope = %token.scope, error = %e,
                              "data-disk lease renew failed transiently; retrying within deadline");
                    }
                }
                FenceDecision::FenceNow => {
                    self.last_success.remove(&project);
                    warn!(project = %project, scope = %token.scope,
                          "data-disk lease lost — self-fencing");
                    self.fence(project, token).await;
                }
            }
        }
        // Forget tracking for disks we no longer hold (torn down / fenced).
        self.last_success.retain(|k, _| still_held.contains(k));
    }
}

/// True iff `tokens` still maps `project` to EXACTLY `token`. The self-fence guard: a
/// concurrent (re)deploy may have rotated the disk token (a fresh, higher-epoch token
/// renewed independently) while a stale renewal was in flight; fencing then would kill
/// the live, freshly-attached VM — a self-inflicted outage. Fence only the holder of
/// the precise token whose renewal was lost.
pub(crate) fn token_still_held(
    tokens: &HashMap<String, FenceToken>,
    project: &str,
    token: &FenceToken,
) -> bool {
    tokens.get(project) == Some(token)
}

/// What [`self_fence_project`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Fenced {
    /// The token isn't held any more, or the VM is killed and its cleanup at work.
    Settled,
    /// Killed, but another operation has the VM: the cleanup is for a later call.
    KilledOnly,
}

/// Self-fence one project whose data-disk lease was lost: kill its Firecracker (stop
/// writes) and detach the disk, so a survivor can safely take over. Guarded on token
/// identity so a redeploy that rotated the token is never killed.
///
/// The kill waits for nothing but the platform lock, whoever has the VM's lock: a deploy or
/// hibernation holds that for longer than the lease lives. Nor does it wait for the VM's end, which
/// would hold up the other projects' renewals.
pub(crate) async fn self_fence_project(
    platform: &Arc<Mutex<PlatformState>>,
    routing: &jkbase_proxy::RoutingTable,
    project_id: &str,
    lost_token: &FenceToken,
) -> Fenced {
    let mut plat = platform.lock().await;
    // Whoever has the disk next may write to it: what is read of it from here on is worth nothing.
    // Before the token's look, as a sleeping disk's copy holds the lease itself.
    let copies = plat.data_disk.copies_of(project_id).cloned();
    if let Some(copies) = &copies {
        let by_copy = copies
            .leases()
            .into_iter()
            .any(|(id, t)| id == project_id && t == *lost_token);
        if by_copy || token_still_held(&plat.disk_tokens, project_id, lost_token) {
            copies.void(project_id, "the disk's lease is lost");
        }
        // Else whoever has the VM's lock ends the copy: its boot finds the view void.
        if by_copy {
            copies.take_lease(project_id);
            let (dd, lease, lost) = (
                plat.data_disk.clone(),
                plat.lease.clone(),
                lost_token.clone(),
            );
            let vm = plat.vm_locks.try_lock(project_id);
            tokio::spawn(async move {
                match vm {
                    Some(vm) => release_data_disk(&dd, &lease, vm.id(), lost).await,
                    None => drop(lease.release(&lost).await),
                }
            });
            return Fenced::Settled;
        }
    }
    // The token leaves the map once the VM that wrote under it is dead, and before the next one
    // starts: while it is there, the Firecrackers known here are the ones to kill.
    if !token_still_held(&plat.disk_tokens, project_id, lost_token) {
        // Token rotated (redeploy) or already released (teardown) — not ours to fence.
        return Fenced::Settled;
    }
    tracing::error!(project = %project_id, scope = %lost_token.scope, epoch = lost_token.epoch,
           "DATA-DISK LEASE LOST — self-fencing: killing Firecracker before any survivor attaches");
    let running = plat.vms.get(project_id).and_then(VmInstance::process);
    let stopping = plat.fc_stopping.get(project_id).copied();
    for fc in running.into_iter().chain(stopping) {
        fc.kill();
    }
    // Tells a hibernation at work that its snapshot is worthless. No later start may re-adopt it.
    plat.vm_incarnations.retire(project_id);
    // An idle VM's sleep ends at once, and lets go of the disk, rather than copy on for minutes.
    plat.sleeps.call_off(project_id);
    handoff::remove(&vm_paths::run(&plat.data_dir, project_id), project_id);

    // Whoever has its lock writes it no route any more ([`crate::routes`]).
    drop_routes(routing, project_id).await;
    let Some(vm) = plat.vm_locks.try_lock(project_id) else {
        return Fenced::KilledOnly;
    };
    let handle = take_handle(&mut plat, &vm);
    match split_vm_id(project_id).1 {
        VmRole::App | VmRole::Db => {
            // No state either: the next request goes through a wake, which queues for the VM's lock.
            plat.vm_states.remove(project_id);
            tokio::spawn(clean_up_fenced(platform.clone(), vm, handle));
        }
        VmRole::Mail => {
            plat.vm_states
                .insert(project_id.to_string(), VmLifecycle::Hibernating);
            tokio::spawn(mail_vm::self_fence(platform.clone(), vm, handle));
        }
    }
    Fenced::Settled
}

/// The end of a fenced VM: once it is dead, let go of the disk, for the survivor's attach.
async fn clean_up_fenced(
    platform: Arc<Mutex<PlatformState>>,
    vm: VmGuard,
    handle: Option<VmInstance>,
) {
    let id = vm.id();
    if let Some(mut handle) = handle
        && let Err(e) = handle.stop().await
    {
        tracing::error!(project = %id, error = %e, "self-fence: Firecracker not confirmed dead");
    }
    // One without a handle, too.
    if let Err(e) = reap_firecracker(id).await {
        tracing::error!(project = %id, error = %e, "self-fence: reaping failed");
    }
    release_hold(&platform, &vm).await;
}

#[cfg(test)]
#[path = "self_fence_tests.rs"]
mod tests;

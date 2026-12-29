//! The operations that boot, replace or remove a project's VMs: wake, deploy (a restart is one too),
//! delete and database drop. Each holds the VM's lock ([`crate::vm_lock`]) from its first look at the
//! VM to its last write, in a task of its own: whoever asked may hang up at any moment, and a
//! half-replaced VM would be left behind if that ended the work.
//!
//! A server that exits meanwhile ends these tasks like a crash would: a VM without its re-adoption
//! record is reaped at the next start, and boots from `live` at the next request.

use crate::boot::Planes;
use crate::deploy::handle_deploy;
use crate::deploy_slots::NewSlots;
use crate::platform::{PlatformState, VmLifecycle, settle_failed_deploy};
use crate::project_facts::live_tree;
use crate::routes::route_of;
use crate::sleeps::GRACE;
use crate::teardown::{handle_teardown, reap_dedicated_db};
use crate::vm_identity::{
    VmRole, base_project_id, booted_by_deploy, deployed_by_wake, proxy_routed, split_vm_id, vm_id,
};
use crate::vm_lock::{VmGuard, lock_vm};
use crate::vm_retire::clear_leftover;
use crate::wake::may_wake;
use crate::wake_vm::boot_vm;
use anyhow::{Context, Result};
use futures_util::FutureExt;
use jkbase_control::api::{DbDropOutcome, DeployCommit, DeployRefused};
use jkbase_proxy::WakeError;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// Outlasts a hibernation at its worst, one that can't be called off (3 s of logs, 60 s of snapshot).
pub(crate) const DEPLOY_WAIT: Duration = Duration::from_secs(80);
/// A delete or drop that finds the VM busy for longer is retried by whoever asked.
pub(crate) const TEARDOWN_WAIT: Duration = Duration::from_secs(30);
/// How long a visitor queues behind whoever has the VM. Outlasts a sleep that is called off, or given up
/// after [`GRACE`].
const VISITOR_WAIT: Duration = Duration::from_secs(30);
const _: () = assert!(GRACE.as_secs() * 2 <= VISITOR_WAIT.as_secs());

type Platform = Arc<Mutex<PlatformState>>;

/// Run `work` to its end even if the caller is dropped.
pub(crate) async fn to_the_end<T: Send + 'static>(
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    tokio::spawn(work).await.context("the VM operation ended")?
}

/// (Re)boot `project_id` on its live tree. Whatever keeps it from starting is a [`DeployRefused`]:
/// nothing was touched, and the control plane puts `live` back.
pub(crate) async fn deploy(planes: Planes, project_id: String, commit: DeployCommit) -> Result<()> {
    to_the_end(async move {
        let refused = |why: String| DeployRefused(format!("project {project_id}: {why}"));
        let generation = |plat: &PlatformState| {
            let g = plat.store.project_generation(&project_id);
            g.map_err(|e| refused(format!("reading it failed ({e:#}); retry deploy")))
        };
        let asked_for = generation(&*planes.platform.lock().await)?;
        let Some(vm) = lock_vm(&planes.platform, &project_id, DEPLOY_WAIT).await else {
            return Err(refused("busy for ~80s; retry deploy".into()).into());
        };
        // It may have queued behind a delete, and the id may have a new owner since.
        if generation(&*planes.platform.lock().await)? != asked_for {
            return Err(refused("deleted meanwhile".into()).into());
        }
        clear_leftover(&planes.platform, &vm).await;
        let tree = live_tree(&planes.platform.lock().await.data_dir, &project_id);
        deploy_locked(&vm, &planes, &tree, asked_for.as_deref(), commit).await
    })
    .await
}

/// Deploy the project's incarnation `generation` from `tree`, its [`live_tree`]. What a panic before
/// left of the VM is cleared already.
pub(crate) async fn deploy_locked(
    vm: &VmGuard,
    planes: &Planes,
    tree: &Path,
    generation: Option<&str>,
    commit: DeployCommit,
) -> Result<()> {
    // Until every VM is up and routed, or what the failed deploy leaves is seen to.
    let _deploying = planes.platform.lock().await.deploying.begin(vm.id());
    let mut slots = NewSlots::default();
    // Until a failure is settled, or its visitors would look for a VM at the route it still has.
    let mut gap = None;
    // One that panics after it took the old VM would leave its route, which visitors then keep fresh.
    let deploy = handle_deploy(vm, planes, tree, generation, commit, &mut slots, &mut gap);
    let done = AssertUnwindSafe(deploy)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("the deploy of {} panicked", vm.id())));
    if done.is_err() {
        let (platform, routing) = (&planes.platform, &planes.routing);
        slots.give_back(vm, platform).await;
        // The app VM last. It is the one whose lock is held already.
        for role in VmRole::ALL.iter().rev().filter(|r| booted_by_deploy(**r)) {
            let id = vm_id(vm.id(), *role);
            let _sibling = match role {
                VmRole::App => None,
                VmRole::Db => match platform.lock().await.vm_locks.try_lock(&id) {
                    Some(held) => Some(held),
                    // Held by another (a delete, a drop): then what is left of that VM is theirs.
                    None => continue,
                },
                VmRole::Mail => continue, // no deploy boots it
            };
            settle_failed_deploy(platform, routing, &id).await;
        }
    }
    done
}

/// The address of VM `id`, for a visitor. One that runs is answered without its lock. Else the visitor
/// queues for the lock like everybody else, looks again, and boots the VM if it still sleeps. Hanging
/// up only leaves the queue: a boot once begun runs to its end.
///
/// A visitor in the queue is no task and holds nothing, and there is one boot per VM at most: a flood
/// of visitors costs no more than their connections.
pub(crate) async fn wake(planes: Planes, id: &str) -> Result<String, WakeError> {
    let asked_for = {
        let plat = planes.platform.lock().await;
        may_wake(&plat, id)?;
        if let Some(ip) = address(&plat, &planes, id).await {
            return Ok(ip);
        }
        generation(&plat, id)?
    };
    let Some(vm) = lock_vm(&planes.platform, id, VISITOR_WAIT).await else {
        return Err(unavailable(id, "busy; retry shortly".into()));
    };
    wake_locked(planes, vm, asked_for).await
}

fn unavailable(id: &str, why: String) -> WakeError {
    WakeError::Unavailable(format!("{id}: {why}"))
}

fn generation(plat: &PlatformState, id: &str) -> Result<Option<String>, WakeError> {
    let g = plat.store.project_generation(base_project_id(id));
    g.map_err(|e| unavailable(id, format!("reading its project failed ({e:#})")))
}

/// [`wake`], for whoever has the VM's lock. It is let go when the boot ends. `asked_for`: the project's
/// incarnation that the VM is wanted of.
pub(crate) async fn wake_locked(
    planes: Planes,
    vm: VmGuard,
    asked_for: Option<String>,
) -> Result<String, WakeError> {
    let id = &vm.id().to_string();
    {
        let plat = planes.platform.lock().await;
        // The visitor of a database was let in by the project of before.
        if asked_for.is_none() || generation(&plat, id)? != asked_for {
            return Err(unavailable(id, "deleted meanwhile".into()));
        }
        may_wake(&plat, id)?;
        if let Some(ip) = address(&plat, &planes, id).await {
            return Ok(ip);
        }
        if !deployed_by_wake(split_vm_id(id).1)
            && !matches!(plat.store.get_vm_allocation(id), Ok(Some(_)))
        {
            return Err(unavailable(id, "not on this host; redeploy it".into()));
        }
    }
    let ended = boot(planes, vm, asked_for).await.context("the wake ended");
    ended
        .flatten()
        .map_err(|e| unavailable(id, format!("{e:#}")))
}

/// Where a visitor finds the VM, if it runs. An app's is its route, there only once it can answer. One
/// the proxy may not route to ([`proxy_routed`]) has none, and is found at its allocation's address.
///
/// `Running` without a handle is a VM that is being stopped, or what a stop that failed left: whoever
/// gets the lock next clears it.
async fn address(plat: &PlatformState, planes: &Planes, id: &str) -> Option<String> {
    if plat.vm_states.get(id) != Some(&VmLifecycle::Running) || !plat.vms.contains_key(id) {
        return None;
    }
    if !proxy_routed(split_vm_id(id).1) {
        return Some(plat.store.get_vm_allocation(id).ok()??.ip);
    }
    route_of(&planes.routing, id).await
}

/// Boot the VM in a task of its own that keeps its lock to the end. Any failure throttles the visitors
/// behind it, who would each repeat it. (Not `async`: the queued visitors would each carry its state.)
fn boot(planes: Planes, vm: VmGuard, generation: Option<String>) -> JoinHandle<Result<String>> {
    tokio::spawn(async move {
        let booted = AssertUnwindSafe(boot_vm(&vm, &planes, generation))
            .catch_unwind()
            .await;
        let booted = booted.unwrap_or_else(|_| Err(anyhow::anyhow!("the boot panicked")));
        if let Err(e) = &booted {
            // The visitor may be gone, and nobody else would tell.
            tracing::warn!(project = %vm.id(), error = %format!("{e:#}"), "wake failed");
            let now = std::time::Instant::now();
            let mut plat = planes.platform.lock().await;
            plat.wake_failures.insert(vm.id().to_string(), now);
        }
        booted
    })
}

/// Remove everything a deleted project has on this host.
pub(crate) async fn teardown(planes: Planes, project_id: String) -> Result<()> {
    to_the_end(async move {
        let Some(vm) = lock_vm(&planes.platform, &project_id, TEARDOWN_WAIT).await else {
            anyhow::bail!("{project_id} is busy; nothing torn down");
        };
        handle_teardown(&vm, &planes).await
    })
    .await
}

/// The tenant's explicit drop of its dedicated database.
pub(crate) async fn drop_dedicated_db(
    platform: Platform,
    project_id: String,
) -> Result<DbDropOutcome> {
    to_the_end(async move {
        let db_id = vm_id(&project_id, VmRole::Db);
        let Some(db) = lock_vm(&platform, &db_id, TEARDOWN_WAIT).await else {
            return Ok(DbDropOutcome::Busy);
        };
        reap_dedicated_db(&project_id, &db, &platform).await
    })
    .await
}

#[cfg(test)]
#[path = "wake_tests.rs"]
mod wakes;

#[cfg(test)]
#[path = "vm_ops_tests.rs"]
mod tests;

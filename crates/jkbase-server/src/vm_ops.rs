//! The operations that replace or remove a project's VMs: deploy (a restart is one too), delete and
//! database drop. Each holds the VM's lock ([`crate::vm_lock`]) from its first look at the VM to its
//! last write, in a task of its own: whoever asked may hang up at any moment, and a half-replaced VM
//! would be left behind if that ended the work.
//!
//! A server that exits meanwhile ends these tasks like a crash would: a VM without its re-adoption
//! record is reaped at the next start, and boots from `live` at the next request.

use crate::boot::Planes;
use crate::deploy::handle_deploy;
use crate::platform::{PlatformState, VmLifecycle, settle_failed_deploy};
use crate::teardown::{handle_teardown, reap_dedicated_db};
use crate::vm_identity::{VmRole, vm_id};
use crate::vm_lock::{VmGuard, VmLocks};
use anyhow::{Context, Result};
use jkbase_control::api::{DbDropOutcome, DeployCommit, DeployRefused};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};

/// Outlasts a hibernation at its worst (3 s of logs, 60 s of snapshot).
pub(crate) const DEPLOY_WAIT: Duration = Duration::from_secs(80);
/// A delete or drop that finds the VM busy for longer is retried by whoever asked.
pub(crate) const TEARDOWN_WAIT: Duration = Duration::from_secs(30);
/// How long a visitor queues behind whoever is replacing the VM.
const VISITOR_WAIT: Duration = Duration::from_secs(30);

type Platform = Arc<Mutex<PlatformState>>;

/// Run `work` to its end even if the caller is dropped.
async fn to_the_end<T: Send + 'static>(
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    tokio::spawn(work).await.context("the VM operation ended")?
}

pub(crate) async fn vm_locks(platform: &Platform) -> VmLocks {
    platform.lock().await.vm_locks.clone()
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
        let (locks, asked_for) = {
            let plat = planes.platform.lock().await;
            (plat.vm_locks.clone(), generation(&plat)?)
        };
        let Some(vm) = locks.lock(&project_id, DEPLOY_WAIT).await else {
            return Err(refused("busy for ~80s; retry deploy".into()).into());
        };
        // It may have queued behind a delete, and the id may have a new owner since.
        if generation(&*planes.platform.lock().await)? != asked_for {
            return Err(refused("deleted meanwhile".into()).into());
        }
        deploy_locked(&vm, &planes, commit).await
    })
    .await
}

async fn deploy_locked(vm: &VmGuard, planes: &Planes, commit: DeployCommit) -> Result<()> {
    let done = handle_deploy(
        vm,
        planes.platform.clone(),
        planes.routing.clone(),
        planes.domains.clone(),
        planes.shipper.clone(),
        commit,
    )
    .await;
    if done.is_err() {
        let (platform, routing) = (&planes.platform, &planes.routing);
        // Held by another (a delete, a drop): then what is left of the database VM is theirs.
        let db_id = vm_id(vm.id(), VmRole::Db);
        if let Some(_db) = vm_locks(platform).await.try_lock(&db_id) {
            settle_failed_deploy(platform, routing, &db_id).await;
        }
        settle_failed_deploy(platform, routing, vm.id()).await;
    }
    done
}

/// Cold-boot an app that has no allocation yet, for the wake that holds `vm`.
pub(crate) async fn deploy_for_wake(planes: Planes, vm: VmGuard) -> Result<()> {
    to_the_end(async move {
        // Boots the version already served: not an activation, so no commit to observe.
        let done = deploy_locked(&vm, &planes, DeployCommit::unobserved()).await;
        if done.is_err() {
            // The visitors queued behind this one must not each repeat it.
            let now = std::time::Instant::now();
            let mut plat = planes.platform.lock().await;
            plat.wake_failures.insert(vm.id().to_string(), now);
        }
        done
    })
    .await
}

/// The platform lock for a wake's look at `id`. One that would have to boot the VM first takes its
/// turn behind whoever is replacing it, and keeps the VM's lock until it has said what it does.
/// The boot itself doesn't hold the VM's lock, so the operations here still wait for `Waking` to go.
pub(crate) async fn look_for_wake<'a>(
    platform: &'a Platform,
    id: &str,
) -> Result<(MutexGuard<'a, PlatformState>, Option<VmGuard>)> {
    let locks = {
        let plat = platform.lock().await;
        if !asleep(&plat, id) {
            return Ok((plat, None));
        }
        if let Some(vm) = plat.vm_locks.try_lock(id) {
            return Ok((plat, Some(vm)));
        }
        plat.vm_locks.clone()
    };
    let Some(vm) = locks.lock(id, VISITOR_WAIT).await else {
        anyhow::bail!("{id} is being deployed or removed; retry shortly");
    };
    let plat = platform.lock().await;
    let vm = asleep(&plat, id).then_some(vm);
    Ok((plat, vm))
}

fn asleep(plat: &PlatformState, id: &str) -> bool {
    matches!(plat.vm_states.get(id), None | Some(VmLifecycle::Hibernated))
}

/// Remove everything a deleted project has on this host.
pub(crate) async fn teardown(platform: Platform, project_id: String) -> Result<()> {
    to_the_end(async move {
        let locks = vm_locks(&platform).await;
        let Some(vm) = locks.lock(&project_id, TEARDOWN_WAIT).await else {
            anyhow::bail!("{project_id} is busy; nothing torn down");
        };
        handle_teardown(&vm, &platform).await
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
        let locks = vm_locks(&platform).await;
        let Some(db) = locks.lock(&db_id, TEARDOWN_WAIT).await else {
            return Ok(DbDropOutcome::Busy);
        };
        reap_dedicated_db(&project_id, &db, &platform).await
    })
    .await
}

#[cfg(test)]
#[path = "vm_ops_tests.rs"]
mod tests;

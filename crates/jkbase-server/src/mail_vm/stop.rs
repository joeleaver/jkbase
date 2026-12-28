//! Bringing a mail VM down for good or for a while, always with proof ([`super::end`]). Each takes the
//! VM's lock and runs to its end, whoever asked for it.

use super::end::{Then, end};
use super::{places, upgrade};
use crate::agent_client::sync_agent;
use crate::deploy::LAST_SYNC;
use crate::offsite::restore_disk::mail::remove_kept;
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_identity::{VmRole, vm_id};
use crate::vm_lock::{VmGuard, lock_vm};
use crate::vm_ops::{TEARDOWN_WAIT, to_the_end};
use anyhow::{Context, Result};
use jkbase_control::store::MailVmLeft;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::error;

/// The lock of `project`'s mail VM.
pub(super) async fn lock(platform: &Mutex<PlatformState>, project: &str) -> Result<VmGuard> {
    let vm = lock_vm(platform, &vm_id(project, VmRole::Mail), TEARDOWN_WAIT).await;
    vm.context("its mail VM is still waking, going to sleep or ending")
}

/// `Ok` once the project's mail VM is proven dead and its disk let go. The next one boots cold: no
/// snapshot is left. Disk, image and slot stay.
pub(super) async fn stop(platform: &Arc<Mutex<PlatformState>>, project: &str) -> Result<()> {
    let (platform, project) = (platform.clone(), project.to_string());
    to_the_end(async move { stop_locked(&platform, &lock(&platform, &project).await?).await }).await
}

/// [`stop`], for the holder of the VM's lock.
pub(super) async fn stop_locked(platform: &Mutex<PlatformState>, vm: &VmGuard) -> Result<()> {
    let ip = {
        let plat = platform.lock().await;
        let running = plat.vm_states.get(vm.id()) == Some(&VmLifecycle::Running);
        plat.store
            .get_vm_allocation(vm.id())?
            .filter(|_| running)
            .map(|a| a.ip)
    };
    if let Some(ip) = ip {
        sync_agent(&ip, LAST_SYNC).await;
    }
    end(platform, vm, None, Then::Down).await
}

/// [`stop_locked`], which goes on if whoever asked for it doesn't wait any more. The lock comes back.
pub(super) async fn stop_held(
    platform: &Arc<Mutex<PlatformState>>,
    vm: VmGuard,
) -> Result<VmGuard> {
    let platform = platform.clone();
    to_the_end(async move {
        stop_locked(&platform, &vm).await?;
        Ok(vm)
    })
    .await
}

/// A project's deletion, as far as it concerns its mail VM. The keeper finishes it: it cuts the
/// client sessions and tells the store. Files the store doesn't call deleted stay, and hold up
/// nobody: the next owner of the name can't claim them.
pub(crate) async fn teardown(
    platform: &Arc<Mutex<PlatformState>>,
    project: &str,
) -> Result<(), String> {
    let (platform, project) = (platform.clone(), project.to_string());
    let ended = to_the_end(async move {
        let vm = lock(&platform, &project).await?;
        let theirs = {
            let plat = platform.lock().await;
            let left = plat.store.mail_vms_to_remove();
            left.and_then(|left| places::may_delete(&plat.data_dir, &project, &left))
        };
        match theirs {
            Ok(()) => end(&platform, &vm, None, Then::Removed).await,
            Err(e) => {
                error!(%project, error = %format!("{e:#}"), "project deleted, its mail disk is not");
                stop_locked(&platform, &vm).await
            }
        }
    });
    ended.await.map_err(|e| format!("{e:#}"))
}

/// Remove everything of `project`'s deleted planes, `left`; then the store may know. Each step may
/// be done again.
pub(super) async fn remove(
    platform: &Arc<Mutex<PlatformState>>,
    project: &str,
    left: &[MailVmLeft],
) -> Result<()> {
    let (platform, project) = (platform.clone(), project.to_string());
    let left: Vec<MailVmLeft> = left.to_vec();
    to_the_end(async move {
        // To the last step: nobody may boot one in places that are being given up.
        let vm = lock(&platform, &project).await?;
        let (store, data_dir) = {
            let plat = platform.lock().await;
            (plat.store.clone(), plat.data_dir.clone())
        };
        places::may_delete(&data_dir, &project, &left)?;
        end(&platform, &vm, None, Then::Removed).await?;
        upgrade::remove_all(&data_dir, &project)?;
        places::unclaim(&data_dir, &project)?;
        for l in left.iter().filter(|l| l.project_id == project) {
            remove_kept(&data_dir, &project, &l.mbx_id)?;
            store.mail_vm_removed(&l.mbx_id)?;
        }
        Ok(())
    })
    .await
}

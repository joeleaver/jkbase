//! Bringing a mail VM down for good or for a while, always with proof ([`Launcher::reap`]).

use super::{cut_off, places};
use crate::agent_client::sync_agent;
use crate::data_disk::release_data_disk;
use crate::handoff;
use crate::platform::{PlatformState, VmLifecycle};
use crate::tap::teardown_tap;
use crate::teardown::{lock_when_db_vm_idle, teardown_sibling};
use crate::vm_identity::{VmRole, vm_id};
use crate::vm_launch::Launcher;
use anyhow::{Context, Result, anyhow, bail};
use jkbase_common::vm_paths;
use jkbase_control::store::MailVmLeft;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::error;

/// `Ok` once the project's mail VM is proven dead and its disk let go. The next one boots cold: no
/// snapshot is left. Disk, image and slot stay.
pub(super) async fn stop(platform: &Arc<Mutex<PlatformState>>, project: &str) -> Result<()> {
    let id = &vm_id(project, VmRole::Mail);
    let ip = {
        let plat = platform.lock().await;
        let running = plat.vm_states.get(id) == Some(&VmLifecycle::Running);
        plat.store
            .get_vm_allocation(id)?
            .filter(|_| running)
            .map(|a| a.ip)
    };
    if let Some(ip) = ip {
        sync_agent(&ip).await;
    }
    let mut plat = lock_when_db_vm_idle(platform, id)
        .await
        .context("its mail VM is still waking or going to sleep")?;
    // Before the kill: a record of it must not outlive it.
    handoff::remove(&vm_paths::run(&plat.data_dir, id), id);
    if let Some(mut vm) = plat.vms.remove(id) {
        let _ = vm.stop().await; // the reap below is what counts
    }
    plat.vm_incarnations.retire(id);
    plat.vm_rootfs_hashes.remove(id);
    plat.wake_failures.remove(id);
    // Whatever comes of the kill, no client finds it running.
    plat.vm_states.remove(id);
    plat.store.remove_snapshot_meta(id)?;
    if let Err(e) = Launcher::of(&plat).reap(id).await {
        cut_off(&plat.store, id).await;
        bail!("its mail VM can't be proven dead: {e}");
    }
    if let Some(token) = plat.disk_tokens.remove(id) {
        let (disk, lease) = (plat.data_disk.clone(), plat.lease.clone());
        release_data_disk(&disk, &lease, id, token).await;
    }
    if let Some(slot) = plat.store.get_vm_allocation(id)? {
        teardown_tap(&slot.tap_device).await?;
    }
    match std::fs::remove_dir_all(vm_paths::snapshots(&plat.data_dir, id)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("its snapshots"),
        _ => Ok(()),
    }
}

/// A project's deletion, as far as it concerns its mail VM. The keeper finishes it: it cuts the
/// client sessions and tells the store. Files the store doesn't call deleted stay, and hold up
/// nobody: the next owner of the name can't claim them.
pub(crate) async fn teardown(
    platform: &Arc<Mutex<PlatformState>>,
    project: &str,
) -> Result<(), String> {
    let theirs = {
        let plat = platform.lock().await;
        let left = plat.store.mail_vms_to_remove();
        left.and_then(|left| places::may_delete(&plat.data_dir, project, &left))
    };
    match theirs {
        Ok(()) => teardown_sibling(project, VmRole::Mail, platform).await,
        Err(e) => {
            error!(%project, error = %format!("{e:#}"), "project deleted, its mail disk is not");
            stop(platform, project).await.map_err(|e| format!("{e:#}"))
        }
    }
}

/// Remove everything of `project`'s deleted planes, `left`; then the store may know. Each step may
/// be done again.
pub(super) async fn remove(
    platform: &Arc<Mutex<PlatformState>>,
    project: &str,
    left: &[MailVmLeft],
) -> Result<()> {
    let (store, data_dir) = {
        let plat = platform.lock().await;
        (plat.store.clone(), plat.data_dir.clone())
    };
    places::may_delete(&data_dir, project, left)?;
    teardown_sibling(project, VmRole::Mail, platform)
        .await
        .map_err(|e| anyhow!(e))?;
    places::unclaim(&data_dir, project)?;
    for l in left.iter().filter(|l| l.project_id == project) {
        store.mail_vm_removed(&l.mbx_id)?;
    }
    Ok(())
}

//! Bringing a mail VM down for good or for a while, always with proof ([`super::end`]).

use super::end::{Then, end};
use super::places;
use crate::agent_client::sync_agent;
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_identity::{VmRole, vm_id};
use anyhow::Result;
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
    end(platform, id, Then::Down).await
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
    let ended = match theirs {
        Ok(()) => end(platform, &vm_id(project, VmRole::Mail), Then::Removed).await,
        Err(e) => {
            error!(%project, error = %format!("{e:#}"), "project deleted, its mail disk is not");
            stop(platform, project).await
        }
    };
    ended.map_err(|e| format!("{e:#}"))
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
    end(platform, &vm_id(project, VmRole::Mail), Then::Removed).await?;
    places::unclaim(&data_dir, project)?;
    for l in left.iter().filter(|l| l.project_id == project) {
        store.mail_vm_removed(&l.mbx_id)?;
    }
    Ok(())
}

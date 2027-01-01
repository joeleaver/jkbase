//! The one way a running mail VM ends, and what becomes of it then ([`Then`]). Its death has to be
//! proven ([`crate::vm_end`]), and that may never come. So **nobody waits for it under the platform
//! lock**, which every wake and deploy of the host needs: only under the VM's own
//! ([`crate::vm_lock`]), which keeps every other operation on it out.
//!
//! Whoever ends one does it in a task that isn't dropped. A server that crashes anywhere here leaves
//! a jail without a hand-off record, which the next one reaps ([`crate::adoption`]); after a panic the
//! next holder of the lock begins anew.

use crate::handoff;
use crate::platform::{PlatformState, VmLifecycle};
use crate::tap::teardown_tap;
use crate::teardown::free_vm;
use crate::vm_end::{free_disk, prove_over};
use crate::vm_launch::Launcher;
use crate::vm_lock::VmGuard;
use crate::vm_retire::take_handle;
use anyhow::{Context, Result, anyhow};
use jkbase_common::vm_paths;
use jkbase_orch::vm::VmInstance;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::error;

/// What becomes of a VM that is down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Then {
    /// Nothing runs and nothing wakes it by itself; the next one boots cold. Disk, image and slot
    /// stay its own.
    Down,
    /// The same, but a client may wake it.
    Asleep,
    /// Everything of it is deleted, its slot too.
    Removed,
}

/// End the VM `vm` is the lock of. `handle`: its, if the caller has taken it already. `Ok` = proven
/// over, and `then` is done.
pub(super) async fn end(
    platform: &Mutex<PlatformState>,
    vm: &VmGuard,
    handle: Option<VmInstance>,
    then: Then,
) -> Result<()> {
    let id = vm.id();
    let launcher = {
        let mut plat = platform.lock().await;
        // Before the kill: a record of it must not outlive it.
        handoff::remove(&vm_paths::run(&plat.data_dir, id), id);
        // Dropped, one we started is killed without being waited for; the reap does the rest.
        drop(handle.or(take_handle(&mut plat, vm)));
        plat.vm_states.insert(id.into(), VmLifecycle::Hibernating);
        Launcher::of(&plat)
    };
    let over = prove_over(platform, &launcher, id).await;
    let (no_snapshot, slot, snapshots) = {
        let mut plat = platform.lock().await;
        match then {
            Then::Down | Then::Removed => {
                plat.vm_states.remove(id);
                plat.wake_failures.remove(id);
            }
            Then::Asleep => drop(plat.vm_states.insert(id.into(), VmLifecycle::Hibernated)),
        }
        (
            plat.store.remove_snapshot_meta(id),
            plat.store.get_vm_allocation(id),
            vm_paths::snapshots(&plat.data_dir, id),
        )
    };
    over.map_err(|e| anyhow!("its mail VM {e}"))?;
    if then == Then::Removed {
        let errors = free_vm(vm, platform, Vec::new()).await;
        return match errors.is_empty() {
            true => Ok(()),
            false => Err(anyhow!(errors.join("; "))),
        };
    }
    let freed = free_disk(platform, vm).await;
    if let Some(slot) = slot? {
        teardown_tap(&slot.tap_device).await?;
    }
    freed?;
    no_snapshot?;
    match std::fs::remove_dir_all(snapshots) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("its snapshots"),
        _ => Ok(()),
    }
}

/// One that the server's start doesn't take over ([`crate::adoption`]).
pub(crate) async fn down(platform: &Mutex<PlatformState>, vm: &VmGuard) -> Result<()> {
    end(platform, vm, None, Then::Down).await
}

/// [`crate::teardown::force_stop_and_cleanup`] of a mail VM: asleep, without a snapshot.
pub(crate) async fn force_stop(
    platform: &Mutex<PlatformState>,
    vm: &VmGuard,
    handle: Option<VmInstance>,
) {
    if let Err(e) = end(platform, vm, handle, Then::Asleep).await {
        error!(vm = %vm.id(), error = %format!("{e:#}"), "mail VM stopped, but not cleanly");
    }
}

/// The lease on its disk is lost: end it, in a task of its own, for the caller has the other disks of
/// the host to see to.
pub(crate) async fn self_fence(
    platform: Arc<Mutex<PlatformState>>,
    vm: VmGuard,
    handle: Option<VmInstance>,
) {
    if let Err(e) = end(&platform, &vm, handle, Then::Down).await {
        error!(vm = %vm.id(), error = %format!("{e:#}"), "self-fence: the mail disk stays attached");
    }
}

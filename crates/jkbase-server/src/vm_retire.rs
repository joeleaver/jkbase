//! Taking a VM down under its lock ([`crate::vm_lock`]). A guest that doesn't answer or a Firecracker
//! that won't die is waited for without the platform lock, which every other project needs.

use crate::data_disk::release_data_disk;
use crate::handoff;
use crate::platform::{PlatformState, VmLifecycle};
use crate::teardown::force_stop_and_cleanup;
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_lock::VmGuard;
use jkbase_common::vm_paths;
use jkbase_orch::vm::VmInstance;
use jkbase_substrate::{DataDiskProvider, FenceToken, Lease};
use std::sync::Arc;
use tokio::sync::Mutex;

/// End what an operation that panicked left of the VM: nobody else has it while its lock is held. A VM
/// that runs, or sleeps holding nothing, is left alone.
pub(crate) async fn clear_leftover(platform: &Mutex<PlatformState>, vm: &VmGuard) {
    let id = vm.id();
    let handle = {
        let mut plat = platform.lock().await;
        // Nobody is at it while we hold its lock.
        plat.sleeps.end(id);
        let whole = match plat.vm_states.get(id) {
            Some(VmLifecycle::Running) => plat.vms.contains_key(id),
            Some(VmLifecycle::Waking | VmLifecycle::Hibernating) => false,
            None | Some(VmLifecycle::Hibernated) => {
                let kept = match split_vm_id(id).1 {
                    VmRole::App | VmRole::Db => plat.disk_tokens.contains_key(id),
                    // Its disk is held on purpose until it is proven dead, which its next boot asks for.
                    VmRole::Mail => false,
                };
                !plat.vms.contains_key(id) && !kept
            }
        };
        if whole {
            return;
        }
        take_handle(&mut plat, vm)
    };
    tracing::error!(project = %id, "an operation on the VM ended halfway; clearing what it left");
    force_stop_and_cleanup(vm, platform, handle).await;
}

/// Take the VM's handle, for the holder of its lock to stop. The disk token stays until the VM is
/// dead, so that its lease is renewed for as long as the guest may write.
pub(crate) fn take_handle(plat: &mut PlatformState, vm: &VmGuard) -> Option<VmInstance> {
    plat.vm_incarnations.retire(vm.id());
    plat.vm_rootfs_hashes.remove(vm.id());
    take_running(plat, vm)
}

/// [`take_handle`] for a hibernation: the VM's incarnation stays, and tells it in the end whether the
/// VM was fenced meanwhile.
pub(crate) fn take_running(plat: &mut PlatformState, vm: &VmGuard) -> Option<VmInstance> {
    let handle = plat.vms.remove(vm.id())?;
    if let Some(fc) = handle.process() {
        plat.fc_stopping.insert(vm.id().to_string(), fc);
    }
    Some(handle)
}

/// What a VM holds on its disk, taken out of the platform state.
pub(crate) struct Hold {
    id: String,
    token: Option<FenceToken>,
    data_disk: Arc<dyn DataDiskProvider>,
    lease: Arc<dyn Lease>,
}

/// Take the hold of a VM that is dead, and its re-adoption record, so that a crash can't bring it back.
pub(crate) fn take_hold(plat: &mut PlatformState, vm: &VmGuard) -> Hold {
    handoff::remove(&vm_paths::run(&plat.data_dir, vm.id()), vm.id());
    plat.fc_stopping.remove(vm.id());
    Hold {
        id: vm.id().to_string(),
        token: plat.disk_tokens.remove(vm.id()),
        data_disk: plat.data_disk.clone(),
        lease: plat.lease.clone(),
    }
}

impl Hold {
    pub(crate) async fn release(self) {
        if let Some(token) = self.token {
            release_data_disk(&self.data_disk, &self.lease, &self.id, token).await;
        }
    }

    /// [`Self::release`] that also detaches a disk nobody holds a lease on.
    pub(crate) async fn release_or_detach(self) -> anyhow::Result<()> {
        match &self.token {
            Some(_) => self.release().await,
            None => self.data_disk.detach(&self.id).await?,
        }
        Ok(())
    }
}

/// Let go of what a stopped VM held, for the next one to take. Unconditional: a failed `stop` or a
/// missing handle must not leave the lease held, or the next boot fails on it. (Attaching refuses a
/// disk that is still in use.) The visits it was handed end here, before the next one starts.
pub(crate) async fn release_hold(platform: &Mutex<PlatformState>, vm: &VmGuard) {
    let hold = {
        let mut plat = platform.lock().await;
        plat.vm_ends.over(vm.id());
        take_hold(&mut plat, vm)
    };
    hold.release().await;
}

//! Taking a VM down under its lock ([`crate::vm_lock`]). A guest that doesn't answer or a Firecracker
//! that won't die is waited for without the platform lock, which every other project needs.

use crate::data_disk::release_data_disk;
use crate::handoff;
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_lock::VmGuard;
use jkbase_orch::vm::VmInstance;
use jkbase_substrate::{DataDiskProvider, FenceToken, Lease};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};

/// The platform lock once no wake of the VM is in flight, or `None` after `wait`. A wake doesn't hold
/// the VM's lock while it boots, and works on the disk and the allocation without the platform lock.
/// (`Hibernating` under the VM's lock is what a hibernation that panicked left: nobody is at work.)
pub(crate) async fn settled<'a>(
    platform: &'a Mutex<PlatformState>,
    vm: &VmGuard,
    wait: Duration,
) -> Option<MutexGuard<'a, PlatformState>> {
    let asked = tokio::time::Instant::now();
    loop {
        let plat = platform.lock().await;
        if plat.vm_states.get(vm.id()) != Some(&VmLifecycle::Waking) {
            return Some(plat);
        }
        drop(plat);
        if asked.elapsed() >= wait {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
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
    handoff::remove(&plat.data_dir.join("run"), vm.id());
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
}

/// Let go of what a stopped VM held, for the next one to take. Unconditional: a failed `stop` or a
/// missing handle must not leave the lease held, or the next boot fails on it. (Attaching refuses a
/// disk that is still in use.)
pub(crate) async fn release_hold(platform: &Mutex<PlatformState>, vm: &VmGuard) {
    let hold = take_hold(&mut *platform.lock().await, vm);
    hold.release().await;
}

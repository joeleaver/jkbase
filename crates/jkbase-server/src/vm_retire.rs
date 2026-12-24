//! Taking a VM down under its lock ([`crate::vm_lock`]). A guest that doesn't answer or a Firecracker
//! that won't die is waited for without the platform lock, which every other project needs.

use crate::data_disk::release_data_disk;
use crate::handoff;
use crate::platform::{PlatformState, VmLifecycle, lifecycle_in_flight};
use crate::vm_lock::VmGuard;
use jkbase_orch::vm::VmInstance;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};

/// The platform lock once no wake or hibernation of the VM is in flight, or `None` after `wait`.
/// Neither holds the VM's lock yet, and both work on without the platform lock: on the disk, the
/// allocation, or a paused Firecracker.
pub(crate) async fn settled<'a>(
    platform: &'a Mutex<PlatformState>,
    vm: &VmGuard,
    wait: Duration,
) -> Option<MutexGuard<'a, PlatformState>> {
    let asked = tokio::time::Instant::now();
    loop {
        let plat = platform.lock().await;
        let state: Option<&VmLifecycle> = plat.vm_states.get(vm.id());
        if !lifecycle_in_flight(state) {
            return Some(plat);
        }
        drop(plat);
        if asked.elapsed() >= wait {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Take the VM's handle, for the holder of its lock to stop. A hibernation or self-fence that comes
/// meanwhile finds none and leaves the VM alone. The disk token stays until the VM is dead, so that
/// its lease is renewed for as long as the guest may write.
pub(crate) fn take_handle(plat: &mut PlatformState, vm: &VmGuard) -> Option<VmInstance> {
    plat.vm_incarnations.retire(vm.id());
    plat.vm_rootfs_hashes.remove(vm.id());
    plat.vms.remove(vm.id())
}

/// Let go of what a stopped VM held, for the next one to take: its re-adoption record, so that a
/// crash can't bring the dead VM back, and its disk. Unconditional: a failed `stop` or a missing
/// handle must not leave the lease held, or the next boot fails on it. (Attaching refuses a disk
/// that is still in use.)
pub(crate) async fn release_hold(platform: &Arc<Mutex<PlatformState>>, vm: &VmGuard) {
    let (token, dd, ls) = {
        let mut plat = platform.lock().await;
        handoff::remove(&plat.data_dir.join("run"), vm.id());
        let token = plat.disk_tokens.remove(vm.id());
        (token, plat.data_disk.clone(), plat.lease.clone())
    };
    if let Some(token) = token {
        release_data_disk(&dd, &ls, vm.id(), token).await;
    }
}

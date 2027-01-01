//! The end of a VM, of whatever role and kind, and what its disk and slot wait for.
//!
//! P0-DISK: a disk is let go only once the VM that wrote it is **proven** dead and its pages are
//! written out. That proof may not come: a Firecracker in the middle of an I/O that hangs survives its
//! SIGKILL until the disk answers. The disk then stays attached and its token in `disk_tokens`, so that
//! its lease is renewed; the VM is cut off from the network; and the next operation that wants the disk
//! asks for the proof again ([`clear_earlier`]).
//!
//! Never called with the platform lock held, which every wake and deploy of the host needs: only under
//! the VM's own ([`crate::vm_lock`]).

use crate::data_disk::{DiskLeaseGuard, close_pin};
use crate::handoff;
use crate::platform::PlatformState;
use crate::tap::{none_ownerless, teardown_tap};
use crate::vm_launch::{Launcher, earlier};
use crate::vm_lock::VmGuard;
use crate::vm_retire::take_hold;
use anyhow::{Context, Result, anyhow};
use jkbase_common::vm_paths;
use jkbase_control::store::Store;
use jkbase_orch::vm::VmInstance;
use tokio::sync::Mutex;
use tracing::error;

/// The VM `id` may still run and shouldn't: at least nothing it sends arrives. Its slot and
/// fence stay. The error is told, not returned, for the caller has a worse one.
pub(crate) async fn cut_off(store: &Store, id: &str) {
    let slot = match store.get_vm_allocation(id) {
        Ok(Some(slot)) => slot,
        Ok(None) => return,
        Err(e) => {
            return error!(vm = %id, error = %e, "its slot can't be read, so it isn't cut off");
        }
    };
    #[cfg(test)]
    CUT_OFF.lock().unwrap().push(slot.tap_device.clone());
    if let Err(e) = teardown_tap(&slot.tap_device).await {
        error!(vm = %id, error = %e, "a VM that may still run can't be cut off");
    }
}

/// The TAPs that [`cut_off`] was to take down, of all tests of the process.
#[cfg(test)]
pub(crate) static CUT_OFF: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Kill what runs as `id` and prove it gone, or else cut it off. May take [`Launcher::reap`]'s whole
/// limit.
async fn prove_dead(
    platform: &Mutex<PlatformState>,
    launcher: &Launcher,
    id: &str,
) -> Result<(), String> {
    // The one we had a handle of, by its pid: it isn't asked what it calls itself by now.
    let ours = platform.lock().await.fc_stopping.get(id).copied();
    let ours = async {
        match ours {
            Some(fc) => earlier::ended(fc).await,
            None => Ok(()),
        }
    };
    let (ours, reaped) = tokio::join!(ours, launcher.reap(id));
    let dead = reaped.and(ours);
    if dead.is_err() {
        let store = platform.lock().await.store.clone();
        cut_off(&store, id).await;
    }
    dead
}

/// [`prove_dead`], and its disk written out: the loop of a disk stays pinned as long as its VM
/// may run, and closing the pin writes the pages. After an `Ok` its disk and slot may be let go,
/// under the platform lock too. The `Err` goes on from "the VM ...".
pub(crate) async fn prove_over(
    platform: &Mutex<PlatformState>,
    launcher: &Launcher,
    id: &str,
) -> Result<(), String> {
    let dead = prove_dead(platform, launcher, id).await;
    dead.map_err(|e| format!("can't be proven dead: {e}"))?;
    let disk = platform.lock().await.data_disk.clone();
    let written = close_pin(&disk, id).await;
    written.map_err(|e| format!("is dead, but its disk isn't written out: {e:#}"))
}

/// Before a VM gets its TAP and disk: nothing of an earlier one runs, and a disk kept because that
/// wasn't sure is let go.
pub(crate) async fn clear_earlier(
    platform: &Mutex<PlatformState>,
    launcher: &Launcher,
    vm: &VmGuard,
) -> Result<()> {
    let over = prove_over(platform, launcher, vm.id()).await;
    over.map_err(|e| anyhow!("an earlier {} {e}", vm.id()))?;
    free_disk(platform, vm).await
}

/// The VM is proven over: its disk is let go, with or without a lease still on it.
pub(crate) async fn free_disk(platform: &Mutex<PlatformState>, vm: &VmGuard) -> Result<()> {
    let hold = take_hold(&mut *platform.lock().await, vm);
    hold.release_or_detach().await
}

/// End the VM `vm` is the lock of, whose `handle` the caller has taken if there was one, and let go of
/// its disk for the next. `Err`: it isn't proven over, and holds its disk on. Then nothing else may boot
/// over it, and the slot isn't free either. The visits it was handed end here.
pub(crate) async fn end_vm(
    platform: &Mutex<PlatformState>,
    vm: &VmGuard,
    handle: Option<VmInstance>,
) -> Result<()> {
    let id = vm.id();
    let launcher = {
        let plat = platform.lock().await;
        // Before the kill: a record of it must not outlive it.
        handoff::remove(&vm_paths::run(&plat.data_dir, id), id);
        Launcher::of(&plat)
    };
    if let Some(mut handle) = handle
        && let Err(e) = handle.stop().await
    {
        error!(vm = %id, error = %format!("{e:#}"), "Firecracker not confirmed dead");
    }
    platform.lock().await.vm_ends.over(id);
    let over = prove_over(platform, &launcher, id).await;
    over.map_err(|e| anyhow!("{id} {e}"))?;
    // P0-TAP: its own is idle from here on, and has to have an owner.
    if let Err(e) = none_ownerless().await {
        error!(vm = %id, error = %format!("{e:#}"), "its TAP stays; no VM is launched until it goes");
    }
    free_disk(platform, vm)
        .await
        .with_context(|| format!("the disk of {id}"))
}

/// A boot of `id` failed before it was committed: end the VM it started, if it got that far, and give
/// back the disk it was to have. That may be kept, as after any end; the caller has its own error.
pub(crate) async fn boot_failed(
    platform: &Mutex<PlatformState>,
    launcher: &Launcher,
    id: &str,
    vm: Option<VmInstance>,
    disk: Option<DiskLeaseGuard>,
) {
    if let Some(mut vm) = vm {
        if let Some(fc) = vm.process() {
            let mut plat = platform.lock().await;
            plat.fc_stopping.insert(id.to_string(), fc);
        }
        if let Err(e) = vm.stop().await {
            error!(vm = %id, error = %format!("{e:#}"), "Firecracker not confirmed dead");
        }
    }
    let over = prove_over(platform, launcher, id).await;
    if let Err(why) = &over {
        error!(vm = %id, error = %why, "its boot failed, and the VM isn't over");
    }
    match (disk, over) {
        (Some(disk), Ok(())) => disk.release().await,
        (Some(disk), Err(_)) => {
            let mut plat = platform.lock().await;
            plat.disk_tokens.insert(id.to_string(), disk.hold());
            return;
        }
        (None, Ok(())) => {}
        // `fc_stopping` stays, for the next one to ask.
        (None, Err(_)) => return,
    }
    platform.lock().await.fc_stopping.remove(id);
}

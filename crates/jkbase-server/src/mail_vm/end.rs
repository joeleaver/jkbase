//! The one way a running mail VM ends. Its death has to be proven, and that may never come: a
//! Firecracker in the middle of an I/O that hangs survives its SIGKILL until the disk answers. So
//! **nobody waits for it under the platform lock**, which every wake and deploy of the host needs:
//!
//! 1. Under the lock [`begin`] marks the VM: `Hibernating`, which every other path takes for an
//!    operation in flight and stays away from, under a marker of its own in `vm_incarnations`.
//! 2. Without the lock it is killed and reaped, [`Launcher::reap`]'s limit at most, and cut off if
//!    that gives no proof. Then its disk is written out ([`super::prove_over`]), which can hang too.
//! 3. Under the lock again, and only if the mark is still this one, the state is settled. Disk and
//!    slot are let go only after both; else the next start asks for them first
//!    ([`super::clear_earlier`]).
//!
//! 2 and 3 run in a task of their own, so whoever began it may be dropped. A server that crashes
//! anywhere here leaves a jail without a hand-off record, which the next one reaps
//! ([`super::adopt`]).

use super::prove_over;
use crate::data_disk::release_data_disk;
use crate::handoff;
use crate::platform::{PlatformState, VmLifecycle, settle_superseded_hibernate};
use crate::tap::teardown_tap;
use crate::teardown::{finish_db_vm_teardown, free_vm_locked, lock_when_db_vm_idle};
use crate::vm_launch::Launcher;
use anyhow::{Context, Result, anyhow, bail};
use jkbase_common::vm_paths;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{error, warn};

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

/// Mark `id` as ending and see to the rest. The caller holds the lock, and nothing else is in
/// flight for `id`. There is no await in here, so the mark is never left without its task.
pub(super) fn begin(
    platform: &Arc<Mutex<PlatformState>>,
    plat: &mut PlatformState,
    id: &str,
    then: Then,
) -> JoinHandle<Result<()>> {
    // Before the kill: a record of it must not outlive it.
    handoff::remove(&vm_paths::run(&plat.data_dir, id), id);
    // Dropped, one we started is killed without being waited for; the reap does the rest.
    drop(plat.vms.remove(id));
    plat.vm_rootfs_hashes.remove(id);
    plat.vm_states.insert(id.into(), VmLifecycle::Hibernating);
    let mark = plat.vm_incarnations.commit(id);
    let (platform, launcher, id) = (platform.clone(), Launcher::of(plat), id.to_string());
    tokio::spawn(async move {
        let over = {
            // Its own task, so that a panic in it is no proof rather than a mark for ever.
            let (platform, id) = (platform.clone(), id.clone());
            tokio::spawn(async move { prove_over(&platform, &launcher, &id).await }).await
        };
        let over = over.unwrap_or_else(|e| Err(format!("can't be proven dead: {e}")));
        settle(&platform, &id, mark, over, then).await
    })
}

async fn settle(
    platform: &Mutex<PlatformState>,
    id: &str,
    mark: u64,
    over: Result<(), String>,
    then: Then,
) -> Result<()> {
    let mut plat = platform.lock().await;
    if !plat.vm_incarnations.is_current(id, mark) {
        bail!("{id} was taken over while it was ending");
    }
    // The state first: nothing below may leave the mark.
    plat.vm_incarnations.retire(id);
    match then {
        Then::Down | Then::Removed => {
            plat.vm_states.remove(id);
            plat.wake_failures.remove(id);
        }
        Then::Asleep => drop(plat.vm_states.insert(id.into(), VmLifecycle::Hibernated)),
    }
    let no_snapshot = plat.store.remove_snapshot_meta(id);
    over.map_err(|e| anyhow!("its mail VM {e}"))?;
    if then == Then::Removed {
        let (slot, data_dir, mut errors) = free_vm_locked(&mut plat, id, Vec::new()).await;
        drop(plat);
        errors.extend(finish_db_vm_teardown(id, slot, &data_dir).await);
        return match errors.is_empty() {
            true => Ok(()),
            false => Err(anyhow!(errors.join("; "))),
        };
    }
    let freed = free_disk(&mut plat, id).await;
    if let Some(slot) = plat.store.get_vm_allocation(id)? {
        teardown_tap(&slot.tap_device).await?;
    }
    freed?;
    no_snapshot?;
    match std::fs::remove_dir_all(vm_paths::snapshots(&plat.data_dir, id)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("its snapshots"),
        _ => Ok(()),
    }
}

/// The VM is proven over: its disk is let go, with or without a lease still on it.
pub(super) async fn free_disk(plat: &mut PlatformState, id: &str) -> Result<()> {
    let Some(token) = plat.disk_tokens.remove(id) else {
        return Ok(plat.data_disk.detach(id).await?);
    };
    let (disk, lease) = (plat.data_disk.clone(), plat.lease.clone());
    release_data_disk(&disk, &lease, id, token).await;
    Ok(())
}

/// End `id` once nothing else is in flight for it. `Ok` = proven dead, and `then` is done.
pub(super) async fn end(platform: &Arc<Mutex<PlatformState>>, id: &str, then: Then) -> Result<()> {
    let ending = {
        let mut plat = lock_when_db_vm_idle(platform, id)
            .await
            .context("its mail VM is still waking, going to sleep or ending")?;
        begin(platform, &mut plat, id, then)
    };
    ending.await?
}

/// [`crate::teardown::force_stop_and_cleanup`] of a mail VM: asleep, without a snapshot.
/// `incarnation`: of the VM whose hibernate gave up, which has marked it itself.
pub(crate) async fn force_stop(
    platform: &Arc<Mutex<PlatformState>>,
    id: &str,
    incarnation: Option<u64>,
) {
    let ended = match incarnation {
        None => end(platform, id, Then::Asleep).await,
        Some(n) => {
            let mut plat = platform.lock().await;
            if !plat.vm_incarnations.is_current(id, n) {
                warn!(vm = %id, "mail VM superseded mid-hibernate; left alone");
                return settle_superseded_hibernate(&mut plat, id);
            }
            let ending = begin(platform, &mut plat, id, Then::Asleep);
            drop(plat);
            ending.await.unwrap_or_else(|e| Err(e.into()))
        }
    };
    if let Err(e) = ended {
        error!(vm = %id, error = %format!("{e:#}"), "mail VM stopped, but not cleanly");
    }
}

/// The lease on its disk is lost, and its token taken off the record by the caller, who holds the
/// lock and found nothing in flight: kill it. Not waited for, since the caller has the other disks
/// of the host to see to.
pub(crate) fn self_fence(platform: &Arc<Mutex<PlatformState>>, plat: &mut PlatformState, id: &str) {
    let ending = begin(platform, plat, id, Then::Down);
    let id = id.to_string();
    tokio::spawn(async move {
        if let Err(e) = ending.await.unwrap_or_else(|e| Err(e.into())) {
            error!(vm = %id, error = %format!("{e:#}"), "self-fence: the mail disk stays attached");
        }
    });
}

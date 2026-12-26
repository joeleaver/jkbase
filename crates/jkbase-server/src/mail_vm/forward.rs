//! An upgrade of a mail server, from the operator's word to a proven new version
//! (docs/managed-mailboxes-design.md §3.6). What it has to keep to is at the top of [`super::upgrade`],
//! which also puts everything back if this is killed or finds something wrong.
//!
//! **It holds up nobody**: a deletion or revocation changes the plane, which is looked at all the
//! while, and ends this wherever it is. Work on files is done by whoever holds the VM's lock,
//! so that a removal comes after its last write.

use super::keeper::{Keeper, blocked};
use super::places;
use super::stop;
use super::upgrade::{self, Kept, inode, sync_parent};
use super::versions::Reached;
use crate::layer_plan::{self, LayerPlan};
use crate::platform::unix_now;
use crate::sparse;
use crate::vm_identity::{VmRole, vm_id};
use crate::vm_lock::VmGuard;
use anyhow::{Context, Result, ensure};
use jkbase_common::storage;
use jkbase_control::store::{MailboxPlane, Store, UpgradeMove};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as SyncMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::task::spawn_blocking;
use tracing::{info, warn};

/// Between two looks whether the plane is still the one that is upgraded.
const STILL_OURS: Duration = Duration::from_millis(500);

/// The plane as this upgrade last wrote it.
struct Driver<'a> {
    k: &'a Keeper,
    store: Store,
    dir: PathBuf,
    seen: SyncMutex<MailboxPlane>,
}

/// Tells the copy, on a thread of its own, that nobody waits for it any more.
struct CallOff(Arc<AtomicBool>);

impl Drop for CallOff {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Upgrade the mail server of `plane`, just begun, or put the old version back. After an `Ok` it is
/// over, or the plane changed meanwhile and the next round sees to it.
pub(super) async fn go(k: &Keeper, plane: &MailboxPlane) -> Result<()> {
    let project = &plane.project_id;
    let (store, dir) = k.store_and_dir().await;
    let d = Driver {
        k,
        store,
        dir,
        seen: SyncMutex::new(plane.clone()),
    };
    let went = tokio::select! {
        biased;
        went = d.forward() => went,
        () = d.changed() => {
            info!(%project, "a mail server's upgrade ends: its mailboxes were changed");
            return Ok(());
        }
    };
    let Err(why) = went else {
        info!(%project, "mail server upgraded");
        return Ok(());
    };
    let why = format!("{why:#}");
    warn!(%project, %why, "a mail server's upgrade goes back");
    match d
        .store
        .step_mail_upgrade(&d.plane(), UpgradeMove::Back(&why))?
    {
        Some(plane) => upgrade::undo(&k.platform, &plane).await,
        None => Ok(()),
    }
}

impl Driver<'_> {
    fn plane(&self) -> MailboxPlane {
        self.seen.lock().unwrap().clone()
    }

    fn step(&self, to: UpgradeMove) -> Result<()> {
        // Held over the write, or `changed` would take it for somebody else's.
        let mut seen = self.seen.lock().unwrap();
        let now = self.store.step_mail_upgrade(&seen, to)?;
        *seen = now.context("its mailboxes were changed")?;
        Ok(())
    }

    /// Returns once the plane isn't as this upgrade wrote it. One that can't be read is no answer.
    async fn changed(&self) {
        loop {
            tokio::time::sleep(STILL_OURS).await;
            let seen = self.seen.lock().unwrap();
            let now = self.store.mailbox_plane(&seen.project_id);
            let ours =
                |p: &MailboxPlane| (&p.mbx_id, p.state_seq) == (&seen.mbx_id, seen.state_seq);
            if now.is_ok_and(|now| !now.as_ref().is_some_and(ours)) {
                return;
            }
        }
    }

    async fn forward(&self) -> Result<()> {
        let (k, vm) = (self.k, &self.k.versions);
        let plane = self.plane();
        let project = plane.project_id.clone();
        let id = vm_id(&project, VmRole::Mail);
        k.sessions.cut_vm(&id);
        ensure!(
            !blocked(&self.store, &project),
            "the project is over its bandwidth cap"
        );
        let kept = Arc::new(Kept::of(&self.dir, &project));

        // Nothing of the disk or the image is changed before all of this is sure.
        let new = self.new_layers(&kept).await?;
        let _room = self.clear_and_make_room(&plane).await?;
        vm.reached(Reached::Cleared).await;
        let up = super::reconcile::incarnation(&*k.platform.lock().await, &id).is_some();
        if !up {
            vm.start(k, &plane).await?;
        }
        let before = vm.holds(k, &plane).await?;
        vm.reached(Reached::BaselineRead).await;

        let lock = stop::lock(&k.platform, &project).await?;
        self.step(UpgradeMove::Copy)?;
        vm.reached(Reached::CopyOnRecord).await;
        k.sessions.cut_vm(&id);
        let lock = stop::stop_held(&k.platform, lock).await?;
        vm.reached(Reached::Stopped).await;
        let (lock, copy_ino) = copy(kept.clone(), lock).await?;
        vm.reached(Reached::CopyWhole).await;
        self.step(UpgradeMove::Try { copy_ino })?;
        vm.reached(Reached::TryOnRecord).await;
        let facts = k.about.facts(&self.store, &self.plane())?;
        let files = kept.clone();
        spawn_blocking(move || {
            std::fs::hard_link(&files.image, &files.old_image).context("keep the mail image")?;
            sync_parent(&files.image)?;
            let made = layer_plan::write_new_mail_image(&new, &facts, &files.image);
            drop(lock);
            made
        })
        .await??;
        vm.reached(Reached::NewImage).await;

        let plane = self.plane();
        vm.start(k, &plane).await.context("the new version")?;
        vm.reached(Reached::NewVersionUp).await;
        let checked = vm.check(k, &plane, &before).await;
        checked.context("the new version")?;
        vm.reached(Reached::Checked).await;
        spawn_blocking(move || prove(&kept.proven)).await??;
        vm.reached(Reached::Proven).await;
        self.step(UpgradeMove::Proven { now: unix_now() })
    }

    /// The layers to go to, each checked.
    async fn new_layers(&self, kept: &Arc<Kept>) -> Result<LayerPlan> {
        let (layers, kept) = (self.dir.join("baselayers"), kept.clone());
        let new = spawn_blocking(move || layer_plan::newer_mail_layers(&layers, &kept.image));
        new.await??.context("it has the newest version already")
    }

    /// Delete what an earlier upgrade left, which the operator gave up, and hold the room for a copy.
    async fn clear_and_make_room(&self, plane: &MailboxPlane) -> Result<super::room::Reserved> {
        let project = plane.project_id.clone();
        let (dir, p) = (self.dir.clone(), plane.clone());
        let lock = stop::lock(&self.k.platform, &project).await?;
        let (disk, reserved) = spawn_blocking(move || {
            // Without its disk, what is kept is the last there is of the mail.
            places::check(&dir, &p)?;
            let disk = std::fs::metadata(places::disk(&dir, &p.project_id));
            let disk = disk.context("the mail disk")?.len();
            upgrade::remove_all(&dir, &p.project_id)?;
            drop(lock);
            let reserved = storage::project_reserved_bytes(&dir, &p.project_id);
            anyhow::Ok((disk, reserved))
        })
        .await??;
        let most = self.store.get_quota(&project)?.storage_bytes_max;
        ensure!(
            reserved.saturating_add(disk) <= most,
            "a copy of the mail disk doesn't fit in the project's storage quota: \
             {disk} bytes beside {reserved}, of {most}"
        );
        self.k.room.reserve_copy(&self.dir, &project)
    }
}

/// Copy the disk of the VM whose lock `vm` is, stopped. The copy is in its place for good when this
/// returns its inode. Dropped, it ends soon, and the lock is let go after the last write.
async fn copy(kept: Arc<Kept>, vm: VmGuard) -> Result<(VmGuard, u64)> {
    let off = Arc::new(AtomicBool::new(false));
    let _call_off = CallOff(off.clone());
    let copied = spawn_blocking(move || {
        let go_on = || !off.load(Ordering::Relaxed);
        sparse::copy(&kept.disk, &kept.part, go_on).context("copy the mail disk")?;
        ensure!(go_on(), "the copy was called off");
        std::fs::rename(&kept.part, &kept.copy)?;
        sync_parent(&kept.copy)?;
        let ino = inode(&kept.copy)?.context("the copy is gone")?;
        Ok((vm, ino))
    });
    copied.await?
}

/// Say of the disk that its version passed its checks, for good.
fn prove(proven: &Path) -> Result<()> {
    std::fs::File::create(proven)?.sync_all()?;
    sync_parent(proven)
}

#[cfg(test)]
#[path = "forward_tests.rs"]
mod tests;

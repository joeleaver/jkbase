//! An upgrade of a mail server, from the operator's word to a proven new version
//! (docs/managed-mailboxes-design.md §3.6). What it has to keep to is at the top of [`super::upgrade`],
//! which also puts everything back if this is killed or finds something wrong.
//!
//! **It holds up nobody**: a deletion or revocation changes the plane, which is looked at all the
//! while, and ends this wherever it is. Work on files is done by whoever holds the VM's lock,
//! so that a removal comes after its last write.

use super::keeper::{Keeper, blocked};
use super::places::{self, sync_parent};
use super::room::Reserved;
use super::stop;
use super::upgrade::{self, Kept, inode};
use super::versions::Reached;
use crate::data_disk::end_copy_for_good;
use crate::layer_plan::{self, LayerPlan};
use crate::platform::unix_now;
use crate::vm_identity::{VmRole, vm_id};
use crate::vm_lock::VmGuard;
use anyhow::{Context, Result, ensure};
use jkbase_common::storage;
use jkbase_control::store::{MailboxPlane, Store, UpgradeMove};
use jkbase_substrate::sparse;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as SyncMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::task::spawn_blocking;
use tracing::{info, warn};

/// Between two looks whether the plane is still the one that is upgraded.
const STILL_OURS: Duration = Duration::from_millis(500);

/// What ended an upgrade before its end.
enum Ended {
    /// Nothing of the old version was changed, nor has it to be started again.
    Refused(anyhow::Error),
    GoesBack(anyhow::Error),
}

/// Any other error puts everything back.
impl<E: Into<anyhow::Error>> From<E> for Ended {
    fn from(e: E) -> Self {
        Self::GoesBack(e.into())
    }
}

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
    let why = match went {
        Ok(()) => {
            info!(%project, "mail server upgraded");
            return Ok(());
        }
        Err(Ended::Refused(why)) => {
            let why = format!("{why:#}");
            warn!(%project, %why, "a mail server isn't upgraded");
            d.store
                .step_mail_upgrade(&d.plane(), UpgradeMove::Refused(&why))?;
            return Ok(());
        }
        Err(Ended::GoesBack(why)) => format!("{why:#}"),
    };
    warn!(%project, %why, "a mail server's upgrade goes back");
    match d
        .store
        .step_mail_upgrade(&d.plane(), UpgradeMove::Back(&why))?
    {
        Some(plane) => upgrade::undo(&k.platform, &plane).await,
        None => Ok(()),
    }
}

#[async_trait::async_trait]
impl jkbase_control::api::MailVersions for Keeper {
    async fn has_newest(&self, project_id: &str) -> Result<bool> {
        let (_, dir) = self.store_and_dir().await;
        let image = Kept::of(&dir, project_id).image;
        let layers = dir.join("baselayers");
        let new = spawn_blocking(move || layer_plan::newer_mail_layers(&layers, &image));
        Ok(new.await??.is_none())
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

    async fn forward(&self) -> Result<(), Ended> {
        let (k, vm) = (self.k, &self.k.versions);
        let plane = self.plane();
        let project = plane.project_id.clone();
        let id = vm_id(&project, VmRole::Mail);
        let kept = Arc::new(Kept::of(&self.dir, &project));

        // Until the copy is on record nothing of the disk or the image is changed. The old version
        // isn't even disturbed before it is sure that there is something to go to, and room for it.
        self.clear(&plane).await?;
        vm.reached(Reached::Cleared).await;
        let new = self.new_layers(&kept).await.map_err(Ended::Refused)?;
        let mut room = self.room_for_a_copy(&kept).map_err(Ended::Refused)?;
        k.sessions.cut_vm(&id);
        if !self.is_up(&id).await {
            vm.start(k, &plane).await?;
            // It may have a larger disk now.
            drop(room);
            room = self.room_for_a_copy(&kept).map_err(Ended::Refused)?;
        }
        let before = match vm.holds(k, &plane).await {
            Ok(holds) => holds,
            Err(e) if self.is_up(&id).await => return Err(Ended::Refused(e)),
            Err(e) => return Err(Ended::GoesBack(e)),
        };
        vm.reached(Reached::BaselineRead).await;

        let lock = stop::lock(&k.platform, &project).await;
        let lock = lock.map_err(Ended::Refused)?;
        let files = kept.clone();
        // Said of the disk by the upgrade before: not of what this one makes of it.
        let lock = spawn_blocking(move || files.forget_proven().map(|()| lock)).await??;
        self.step(UpgradeMove::Copy)?;
        vm.reached(Reached::CopyOnRecord).await;
        k.sessions.cut_vm(&id);
        let lock = stop::stop_held(&k.platform, lock).await?;
        vm.reached(Reached::Stopped).await;
        let lock = end_copy_for_good(&k.platform, lock).await?;
        let (lock, copy_ino) = copy(kept.clone(), lock).await?;
        drop(room); // the file says it all now
        vm.reached(Reached::CopyWhole).await;
        self.step(UpgradeMove::Try { copy_ino })?;
        vm.reached(Reached::TryOnRecord).await;
        let facts = k.about.facts(&self.store, &self.plane(), &new, None)?;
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
        let lock = stop::lock(&k.platform, &project).await?;
        prove(kept, &self.dir, &plane, lock).await?;
        vm.reached(Reached::Proven).await;
        Ok(self.step(UpgradeMove::Proven { now: unix_now() })?)
    }

    async fn is_up(&self, id: &str) -> bool {
        super::reconcile::incarnation(&*self.k.platform.lock().await, id).is_some()
    }

    /// The layers to go to, each checked.
    async fn new_layers(&self, kept: &Arc<Kept>) -> Result<LayerPlan> {
        let (layers, kept) = (self.dir.join("baselayers"), kept.clone());
        let new = spawn_blocking(move || layer_plan::newer_mail_layers(&layers, &kept.image));
        let new = new.await??.context("it has the newest version already")?;
        // Asked while the old one still serves.
        self.k
            .about
            .source
            .address(&new, &self.plane().project_id)?;
        Ok(new)
    }

    /// Delete the copy an earlier upgrade kept, which the operator gave up: no record names it any
    /// more, so it goes whatever becomes of this one.
    async fn clear(&self, plane: &MailboxPlane) -> Result<()> {
        let (dir, p) = (self.dir.clone(), plane.clone());
        let lock = stop::lock(&self.k.platform, &plane.project_id).await?;
        spawn_blocking(move || {
            let _lock = lock;
            // Without its disk, what is kept is the last there is of the mail.
            places::check(&dir, &p)?;
            Kept::of(&dir, &p.project_id).remove()
        })
        .await?
    }

    /// Hold the room for a copy of the disk; an `Err` if the project or the host hasn't got it.
    fn room_for_a_copy(&self, kept: &Kept) -> Result<Reserved> {
        let project = self.plane().project_id;
        ensure!(
            !blocked(&self.store, &project),
            "the project is over its bandwidth cap"
        );
        let len = |file: &Path| anyhow::Ok(std::fs::metadata(file)?.len());
        let disk = len(&kept.disk).context("the mail disk")?;
        // The image is kept too.
        let more = disk.saturating_add(len(&kept.image).context("the mail image")?);
        let has = storage::project_reserved_bytes(&self.dir, &project);
        let most = self.store.get_quota(&project)?.storage_bytes_max;
        ensure!(
            has.saturating_add(more) <= most,
            "a copy of the mail disk doesn't fit in the project's storage quota: \
             {more} bytes beside {has}, of {most}"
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
        std::fs::rename(&kept.part, &kept.copy)?;
        sync_parent(&kept.copy)?;
        let ino = inode(&kept.copy)?.context("the copy is gone")?;
        Ok((vm, ino))
    });
    copied.await?
}

/// Say of the disk of `plane`, whose VM's lock `vm` is, that its version passed its checks, for good.
async fn prove(kept: Arc<Kept>, dir: &Path, plane: &MailboxPlane, vm: VmGuard) -> Result<()> {
    let (dir, plane) = (dir.to_path_buf(), plane.clone());
    spawn_blocking(move || {
        let _vm = vm;
        // Or it was deleted before the lock was ours, and this would be left behind.
        places::check(&dir, &plane)?;
        std::fs::File::create(&kept.proven)?.sync_all()?;
        sync_parent(&kept.proven)
    })
    .await?
}

#[cfg(test)]
#[path = "forward_tests.rs"]
pub(super) mod tests;

//! The way back from an upgrade of a mail server (docs/managed-mailboxes-design.md §3.6), and what
//! becomes of the disk it kept. Which step was reached is on record (`store/mailbox_upgrade.rs`),
//! written before it was taken; the files tell the rest.
//!
//! **What whoever goes forward has to keep to**, for the way back to be right wherever it is killed:
//! - the copy is made as [`vm_paths::kept_part`] and becomes [`vm_paths::kept`] when it is whole and
//!   on the disk for good. Only then is its inode put on record, and only then does anything touch the
//!   disk itself;
//! - the image of before is kept, whole at once, after that inode is on record and before the image
//!   is replaced;
//! - what an earlier upgrade kept is deleted, for good, before the VM goes down.
//!
//! So without an inode on record disk and image are the old version's, and an image that is kept
//! isn't back yet.

use super::{places, stop};
use crate::platform::PlatformState;
use crate::vm_identity::{VmRole, vm_id};
use crate::vm_ops::to_the_end;
use anyhow::{Context, Result, bail};
use jkbase_common::vm_paths;
use jkbase_control::store::{MailboxPlane, PlaneState, PlaneStep, Store, UpgradeMove, UpgradeStep};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{error, info};

/// Whether `plane` has an upgrade nobody drives any more. In any state: one that failed or was
/// revoked in the middle, or was enabled again since, may have the new version's disk.
pub(super) fn to_undo(plane: &MailboxPlane) -> bool {
    let step = plane.upgrade.as_ref().map(|u| u.step);
    // Just begun, it has yet to be driven.
    let begun = step == Some(UpgradeStep::Asked) && plane.state == PlaneState::Upgrading;
    plane.in_upgrade() && !begun
}

/// Put the old version's disk and layers back, with the VM proven dead. After an `Ok` the plane is as
/// if never upgraded, or it changed meanwhile and the next round looks again. May be done again from
/// wherever it was killed.
pub(super) async fn undo(platform: &Arc<Mutex<PlatformState>>, plane: &MailboxPlane) -> Result<()> {
    let (platform, plane) = (platform.clone(), plane.clone());
    to_the_end(async move {
        let project = plane.project_id.clone();
        // To the last step: no removal takes the places away meanwhile, and nothing boots in them.
        let vm = stop::lock(&platform, &project).await?;
        let (store, data_dir) = {
            let plat = platform.lock().await;
            (plat.store.clone(), plat.data_dir.clone())
        };
        let Some(plane) = going_back(&store, &plane)? else {
            return Ok(());
        };
        stop::stop_locked(&platform, &vm).await?;
        let (dir, p) = (data_dir.clone(), plane.clone());
        let back = tokio::task::spawn_blocking(move || put_back(&dir, &p)).await??;
        if let Disk::Lost(why) = back {
            // Nothing boots: an unfinished upgrade forbids it. Asked again, for the operator may
            // find the disk.
            if matches!(plane.state, PlaneState::Upgrading | PlaneState::Starting) {
                store.step_mailbox_plane(&plane, PlaneStep::Failed(why))?;
            }
            bail!("the upgrade can't be undone: {why}");
        }
        if store
            .step_mail_upgrade(&plane, UpgradeMove::IsBack)?
            .is_some()
        {
            let why = plane.upgrade.and_then(|u| u.why);
            error!(%project, why, "mail server's upgrade undone; it has its old version and disk");
        }
        Ok(())
    })
    .await
}

/// The plane with step `Back` on record, from which on its VM may not run. `None`: it isn't as `seen`
/// any more.
fn going_back(store: &Store, seen: &MailboxPlane) -> Result<Option<MailboxPlane>> {
    let step = seen.upgrade.as_ref().map(|u| u.step);
    if step != Some(UpgradeStep::Back) {
        let why = format!("interrupted at step {step:?}, {:?}", seen.state);
        return store.step_mail_upgrade(seen, UpgradeMove::Back(&why));
    }
    let now = store.mailbox_plane(&seen.project_id)?;
    Ok(now.filter(|p| (&p.mbx_id, p.state_seq) == (&seen.mbx_id, seen.state_seq)))
}

#[derive(Debug, PartialEq, Eq)]
enum Disk {
    InPlace,
    /// Neither file is the old version's disk, for this reason. Nothing was touched.
    Lost(&'static str),
}

/// What an upgrade of `project`'s mail server keeps, or was making to keep.
struct Kept {
    disk: PathBuf,
    copy: PathBuf,
    part: PathBuf,
    image: PathBuf,
    old_image: PathBuf,
}

impl Kept {
    fn of(data_dir: &Path, project: &str) -> Self {
        let disk = places::disk(data_dir, project);
        let image = vm_paths::metadata_image(data_dir, &vm_id(project, VmRole::Mail));
        Self {
            copy: vm_paths::kept(&disk),
            part: vm_paths::kept_part(&disk),
            old_image: vm_paths::kept(&image),
            disk,
            image,
        }
    }

    /// Delete it all, for good.
    fn remove(&self) -> Result<()> {
        for path in [&self.copy, &self.part, &self.old_image] {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("remove {}", path.display()));
                }
                _ => {}
            }
        }
        sync_parent(&self.disk)?;
        sync_parent(&self.image)
    }
}

/// The VM is down.
fn put_back(data_dir: &Path, plane: &MailboxPlane) -> Result<Disk> {
    let kept = Kept::of(data_dir, &plane.project_id);
    if !places::are_of(data_dir, plane)? {
        return Ok(Disk::Lost("the mail disk is another plane's"));
    }
    let recorded = plane.upgrade.as_ref().and_then(|u| u.copy_ino);
    match (recorded, inode(&kept.disk)?, inode(&kept.copy)?) {
        // Never touched; the copy may not even be whole.
        (None, Some(_), _) => {}
        (None, None, _) => return Ok(Disk::Lost("the mail disk is missing")),
        // Put back already.
        (Some(ino), Some(disk), _) if disk == ino => {}
        (Some(ino), _, Some(copy)) if copy == ino => {
            std::fs::rename(&kept.copy, &kept.disk).context("put the old mail disk back")?;
            sync_parent(&kept.disk)?;
        }
        (Some(_), ..) => return Ok(Disk::Lost("the copy of the mail disk is missing")),
    }
    // Its secret is the old one; the next boot writes the one on record, over these layers.
    if recorded.is_some() && kept.old_image.try_exists()? {
        std::fs::rename(&kept.old_image, &kept.image).context("put the old mail image back")?;
        sync_parent(&kept.image)?;
    }
    kept.remove()?;
    Ok(Disk::InPlace)
}

/// Delete what a good upgrade kept, once its time is over.
pub(super) async fn expire(
    store: &Store,
    data_dir: &Path,
    plane: &MailboxPlane,
    now: u64,
) -> Result<()> {
    let over = plane.upgrade.as_ref().is_some_and(|u| {
        u.step == UpgradeStep::Kept && u.kept_until_unix.is_some_and(|until| until <= now)
    });
    if !over {
        return Ok(());
    }
    let (dir, p) = (data_dir.to_path_buf(), plane.clone());
    tokio::task::spawn_blocking(move || {
        // Without its disk the copy is the last there is of the mail.
        places::check(&dir, &p)?;
        remove_kept(&dir, &p.project_id)
    })
    .await??;
    if store.mail_upgrade_copy_gone(plane)? {
        info!(project = %plane.project_id, "the mail disk from before the upgrade is deleted");
    }
    Ok(())
}

/// Delete what an upgrade of `project`'s mail server left, whatever came of it.
pub(super) fn remove_kept(data_dir: &Path, project: &str) -> Result<()> {
    Kept::of(data_dir, project).remove()
}

fn inode(path: &Path) -> Result<Option<u64>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m.ino())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("look at {}", path.display())),
    }
}

/// A rename or deletion there is on the disk for good. No directory: nothing to lose in it.
fn sync_parent(path: &Path) -> Result<()> {
    let dir = path.parent().context("a file is in a directory")?;
    match std::fs::File::open(dir) {
        Ok(dir) => dir.sync_all().context("sync a directory of mail VMs"),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
#[path = "upgrade_tests.rs"]
mod tests;

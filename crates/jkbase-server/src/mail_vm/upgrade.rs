//! The way back from an upgrade of a mail server (docs/managed-mailboxes-design.md §3.6), and what
//! becomes of the disk it kept. Which step was reached is on record (`store/mailbox_upgrade.rs`),
//! written before it was taken; the files tell the rest.
//!
//! **What [`super::forward`] has to keep to**, for the way back to be right wherever it is killed:
//! - it works in the keeper's own step for the project, from begin to end, so that nothing here runs
//!   beside it. The next step finds a record past `Asked` only if it died. One still at `Asked` is
//!   driven from there, by whichever server finds it;
//! - before `Copying` is on record, all that an earlier upgrade left is deleted, for good: what it kept
//!   first of all, and [`vm_paths::proven`] last, for one that is refused leaves the disk as it is;
//! - the copy is made as [`vm_paths::kept_part`] and becomes [`vm_paths::kept`] when it is whole and
//!   on the disk for good. Only then is its inode put on record, and only then does anything touch the
//!   disk itself;
//! - the image of before is kept as a hard link, after that inode is on record, and the link is on the
//!   disk for good before the image is replaced, for good too;
//! - when all checks have passed, `proven` is made, for good, and only then is the plane opened.
//!
//! So without an inode on record disk and image are the old version's, and an image that is kept
//! isn't back yet. **A disk that is `proven` is never replaced**: a control store put back from a
//! backup may be of the middle of an upgrade that went well long ago.

use super::{places, stop};
use crate::data_disk::end_copy_for_good;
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
    // A newer version's state isn't ours.
    plane.in_upgrade() && !begun && plane.state != PlaneState::Unknown
}

/// Put the old version's disk and layers back, with the VM proven dead; or end the upgrade with the
/// new version, if that is proven. After an `Ok` the upgrade is over, or the plane changed meanwhile
/// and the next round looks again. May be done again from wherever it was killed.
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
        let proven = Kept::of(&data_dir, &project).proven.try_exists()?;
        let Some(plane) = going_back(&store, &plane, proven)? else {
            return Ok(());
        };
        stop::stop_locked(&platform, &vm).await?;
        let _vm = end_copy_for_good(&platform, vm).await?;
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
        let over = match new_is_proven(&plane, proven) {
            true => UpgradeMove::Stays,
            false => UpgradeMove::IsBack,
        };
        if store.step_mail_upgrade(&plane, over)?.is_some() {
            let why = plane.upgrade.and_then(|u| u.why);
            error!(%project, why, "mail server's upgrade was interrupted and is ended");
        }
        Ok(())
    })
    .await
}

/// Whether the disk that is said to be `proven` is the new version's. One of before the copy may be
/// from an earlier upgrade.
fn new_is_proven(plane: &MailboxPlane, proven: bool) -> bool {
    proven && plane.upgrade.as_ref().is_some_and(|u| u.copied)
}

/// The plane with step `Back` on record, from which on its VM may not run. `None`: it isn't as `seen`
/// any more.
fn going_back(store: &Store, seen: &MailboxPlane, proven: bool) -> Result<Option<MailboxPlane>> {
    let step = seen.upgrade.as_ref().map(|u| u.step);
    if step != Some(UpgradeStep::Back) {
        let end = match new_is_proven(seen, proven) {
            true => "; the new version had passed its checks and stays",
            false => "",
        };
        let why = format!("interrupted at step {step:?}, {:?}{end}", seen.state);
        return store.step_mail_upgrade(seen, UpgradeMove::Back(&why));
    }
    let now = store.mailbox_plane(&seen.project_id)?;
    Ok(now.filter(|p| (&p.mbx_id, p.state_seq) == (&seen.mbx_id, seen.state_seq)))
}

#[derive(Debug, PartialEq, Eq)]
enum Disk {
    /// The one to boot, with its layers: the old version's, or a proven new one.
    InPlace,
    /// Neither file is the old version's disk, for this reason. Nothing was touched.
    Lost(&'static str),
}

/// What an upgrade of `project`'s mail server keeps, or was making to keep.
pub(super) struct Kept {
    pub(super) disk: PathBuf,
    pub(super) copy: PathBuf,
    pub(super) part: PathBuf,
    pub(super) image: PathBuf,
    pub(super) old_image: PathBuf,
    /// Not kept, but said of `disk`.
    pub(super) proven: PathBuf,
}

impl Kept {
    pub(super) fn of(data_dir: &Path, project: &str) -> Self {
        let disk = places::disk(data_dir, project);
        let image = vm_paths::metadata_image(data_dir, &vm_id(project, VmRole::Mail));
        Self {
            copy: vm_paths::kept(&disk),
            part: vm_paths::kept_part(&disk),
            old_image: vm_paths::kept(&image),
            proven: vm_paths::proven(&disk),
            disk,
            image,
        }
    }

    /// Delete it all, for good.
    pub(super) fn remove(&self) -> Result<()> {
        self.remove_these(&[&self.copy, &self.part, &self.old_image])
    }

    /// The disk is about to be a version's that has yet to be proven.
    pub(super) fn forget_proven(&self) -> Result<()> {
        self.remove_these(&[&self.proven])
    }

    fn remove_these(&self, these: &[&Path]) -> Result<()> {
        for path in these {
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
    // As if it had never been touched.
    let recorded = match kept.proven.try_exists()? {
        true => None,
        false => recorded,
    };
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
    // In a hold it may yet be wanted: nobody has seen the restored disk serve.
    let over = !plane.in_restore()
        && plane.upgrade.as_ref().is_some_and(|u| {
            u.step == UpgradeStep::Kept && u.kept_until_unix.is_some_and(|until| until <= now)
        });
    if !over {
        return Ok(());
    }
    let (dir, p) = (data_dir.to_path_buf(), plane.clone());
    tokio::task::spawn_blocking(move || {
        // Without its disk the copy is the last there is of the mail.
        places::check(&dir, &p)?;
        Kept::of(&dir, &p.project_id).remove()
    })
    .await??;
    if store.mail_upgrade_copy_gone(plane)? {
        info!(project = %plane.project_id, "the mail disk from before the upgrade is deleted");
    }
    Ok(())
}

/// Delete all that upgrades of `project`'s mail server left, whatever came of them.
pub(super) fn remove_all(data_dir: &Path, project: &str) -> Result<()> {
    let kept = Kept::of(data_dir, project);
    kept.remove()?;
    kept.forget_proven()
}

pub(super) fn inode(path: &Path) -> Result<Option<u64>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(m.ino())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("look at {}", path.display())),
    }
}

/// A rename or deletion there is on the disk for good. No directory: nothing to lose in it.
pub(super) fn sync_parent(path: &Path) -> Result<()> {
    let dir = path.parent().context("a file is in a directory")?;
    match std::fs::File::open(dir) {
        Ok(dir) => dir.sync_all().context("sync a directory of mail VMs"),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
#[path = "upgrade_tests.rs"]
pub(super) mod tests;

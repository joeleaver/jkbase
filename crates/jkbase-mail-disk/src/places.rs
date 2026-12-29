//! Whose the files in a mail VM's places are.
//!
//! Everything of a mail VM goes by its project's name, which can get another plane and another
//! owner. So a file beside each disk names the plane it was made for (P0-MBX-HOST), written before
//! the disk is: **a disk that names nobody, or somebody else, is never booted and never deleted**,
//! whatever the store says. The store may have been put back from a backup and know less. For a disk
//! that was itself put back, the file says that too ([`super::restore_mark`]).

use super::restore_mark::{self, Mark};
use anyhow::{Context, Result, ensure};
use jkbase_common::vm_paths;
use jkbase_common::vm_role::{VmRole, vm_id};
use jkbase_control::store::{MailVmLeft, MailboxPlane};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub fn marker(data_dir: &Path, project: &str) -> PathBuf {
    let id = vm_id(project, VmRole::Mail);
    vm_paths::data_disks(data_dir, VmRole::Mail).join(format!("{id}.mbx"))
}

pub fn disk(data_dir: &Path, project: &str) -> PathBuf {
    let id = vm_id(project, VmRole::Mail);
    vm_paths::data_disks(data_dir, VmRole::Mail).join(format!("{id}.img"))
}

pub fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read(path) {
        // Whose it is must be told though what follows is damaged: or it could never be deleted.
        Ok(text) => Ok(Some(String::from_utf8_lossy(&text).into_owned())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// `text` at `path`, whole or not at all, and for good.
pub fn write(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("a marker is in a directory")?;
    std::fs::create_dir_all(dir)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut file = std::fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// A rename or deletion there is on the disk for good. No directory: nothing to lose in it.
pub fn sync_parent(path: &Path) -> Result<()> {
    let dir = path.parent().context("a file is in a directory")?;
    match std::fs::File::open(dir) {
        Ok(dir) => dir.sync_all().context("sync a directory of mail VMs"),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// The plane the disk of `project` was made for, and the mark of its restore. A mark that can't be read
/// is an error: it may say that the disk must not boot.
pub fn owner_and_mark(
    data_dir: &Path,
    project: &str,
) -> Result<Option<(String, Option<Mark>)>> {
    let path = marker(data_dir, project);
    let Some(text) = read(&path)? else {
        return Ok(None);
    };
    // An id that is damaged is nobody's here; `restore-disk` names such a disk, with the way out.
    let Some((id, mark)) = text.split_once('\n') else {
        return Ok(Some((text, None)));
    };
    let mark = serde_json::from_str(mark);
    let mark = mark.with_context(|| format!("the mark in {} can't be read", path.display()))?;
    Ok(Some((id.into(), Some(mark))))
}

/// The plane the disk of `project` was made for.
pub fn owner(data_dir: &Path, project: &str) -> Result<Option<String>> {
    let text = read(&marker(data_dir, project))?;
    Ok(text.map(|t| t.split('\n').next().unwrap_or_default().to_string()))
}

/// Whether the files in the places of its project are `plane`'s. `Err` while its disk is being put back:
/// what the row says of an upgrade was of the disk before.
pub fn are_of(data_dir: &Path, plane: &MailboxPlane) -> Result<bool> {
    ensure!(
        restore_mark::unfinished(data_dir, plane)?.is_none(),
        "the mail disk of {} was put back from a copy, and isn't through",
        plane.project_id
    );
    Ok(owner(data_dir, &plane.project_id)?.as_deref() == Some(&plane.mbx_id))
}

/// `Ok` if what is there is `plane`'s. One that was ever `on` has a disk: without it, its mail
/// is gone, and an empty one must not take its place in silence, whatever its state is by now. One that
/// was put back has to be through ([`restore_mark::may_boot`]).
pub fn check(data_dir: &Path, plane: &MailboxPlane) -> Result<()> {
    check_for(data_dir, plane, None)
}

/// The same for a boot that carries out the steps after the restore `steps`, if there is one.
pub fn check_for(data_dir: &Path, plane: &MailboxPlane, steps: Option<u64>) -> Result<()> {
    let project = &plane.project_id;
    let owner = owner(data_dir, project)?;
    ensure!(
        owner.as_deref() == Some(&plane.mbx_id),
        "the mail disk of {project} is of {owner:?}, not of {}",
        plane.mbx_id
    );
    restore_mark::may_boot(data_dir, plane, steps)?;
    ensure!(
        !plane.had_disk() || disk(data_dir, project).try_exists()?,
        "the mail disk of {project} is missing"
    );
    Ok(())
}

/// Make the places of `plane` its own, before anything is put there. `first`: nothing of this
/// plane was ever made, so nothing may be there.
pub fn claim(data_dir: &Path, plane: &MailboxPlane, first: bool) -> Result<()> {
    let project = &plane.project_id;
    let owner = owner(data_dir, project)?;
    if !first && owner.as_deref() == Some(&plane.mbx_id) {
        return Ok(());
    }
    let image = vm_paths::metadata_image(data_dir, &vm_id(project, VmRole::Mail));
    let disk = disk(data_dir, project);
    ensure!(
        owner.is_none()
            && !disk.try_exists()?
            && !vm_paths::kept(&disk).try_exists()?
            && !image.try_exists()?,
        "files of another mail VM ({owner:?}) are in the places of {project}'s"
    );
    write(&marker(data_dir, project), &plane.mbx_id)
}

/// Whether the files in `project`'s places may be deleted for `left`, all the planes of that
/// project that the store says are deleted.
pub fn may_delete(data_dir: &Path, project: &str, left: &[MailVmLeft]) -> Result<()> {
    match owner(data_dir, project)? {
        Some(id) => ensure!(
            left.iter()
                .any(|l| l.project_id == project && l.mbx_id == id),
            "the mail disk of {project} is of {id}, which the store doesn't call deleted"
        ),
        None => {
            let disk = disk(data_dir, project);
            ensure!(
                !disk.try_exists()? && !vm_paths::kept(&disk).try_exists()?,
                "the mail disk of {project} doesn't say whose it is"
            );
        }
    }
    Ok(())
}

/// The last of a removal.
pub fn unclaim(data_dir: &Path, project: &str) -> Result<()> {
    restore_mark::remove(data_dir, project)?;
    match std::fs::remove_file(marker(data_dir, project)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).context("remove the disk's marker"),
        _ => Ok(()),
    }
}

/// How large the disk is, in MiB; `None` if there is none.
pub fn disk_mib(data_dir: &Path, project: &str) -> Result<Option<u64>> {
    mib(&disk(data_dir, project))
}

/// The same of the copy an upgrade makes of it, whole or in part.
pub fn copy_mib(data_dir: &Path, project: &str) -> Result<Option<u64>> {
    let disk = disk(data_dir, project);
    let whole = mib(&vm_paths::kept(&disk))?;
    Ok(whole.or(mib(&vm_paths::kept_part(&disk))?))
}

fn mib(file: &Path) -> Result<Option<u64>> {
    match std::fs::metadata(file) {
        Ok(m) => Ok(Some(m.len() >> 20)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The projects with something in `mail/` that isn't in `known`: left alone, and told.
pub fn unknown(data_dir: &Path, known: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let root = vm_paths::root(data_dir, VmRole::Mail);
    let mut found = Vec::new();
    for dir in ["data-disks", "snapshots", "content-images", "run"] {
        for entry in std::fs::read_dir(root.join(dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = name
                .split_once(".mail")
                .is_some_and(|(project, _)| known(project));
            if !ours {
                found.push(entry.path());
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plane(mbx_id: &str, state: &str) -> MailboxPlane {
        serde_json::from_value(serde_json::json!({
            "mbx_id": mbx_id, "project_id": "shop", "tenant_id": "t", "generation": "g",
            "state": state, "max_mailboxes": 1, "created_unix": 0,
        }))
        .unwrap()
    }

    fn left(mbx_id: &str) -> MailVmLeft {
        MailVmLeft {
            mbx_id: mbx_id.into(),
            project_id: "shop".into(),
            deleted_unix: 0,
        }
    }

    #[test]
    fn a_disk_serves_only_the_plane_it_was_made_for() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let (old, new) = (plane("old", "starting"), plane("new", "starting"));
        assert!(check(d, &old).is_err());
        claim(d, &old, true).unwrap();
        check(d, &old).unwrap();
        claim(d, &old, false).expect("a second try");
        assert!(
            claim(d, &old, true).is_err(),
            "first, yet something is there"
        );
        assert!(check(d, &new).is_err());
        assert!(claim(d, &new, true).is_err() && claim(d, &new, false).is_err());

        assert!(check(d, &plane("old", "on")).is_err(), "on, but no disk");
        for state in ["starting", "failed", "revoked"] {
            let mut was_on = plane("old", state);
            was_on.disk_made = true;
            assert!(check(d, &was_on).is_err(), "{state}, and was on");
        }
        std::fs::write(disk(d, "shop"), b"mail").unwrap();
        check(d, &plane("old", "on")).unwrap();
    }

    #[test]
    fn a_disk_of_nobody_is_neither_taken_nor_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir_all(vm_paths::data_disks(d, VmRole::Mail)).unwrap();
        may_delete(d, "shop", &[left("old")]).expect("nothing there");
        // Or the copy of one, which an upgrade made.
        for disk in [disk(d, "shop"), vm_paths::kept(&disk(d, "shop"))] {
            std::fs::write(&disk, b"mail").unwrap();
            assert!(claim(d, &plane("new", "starting"), false).is_err());
            assert!(may_delete(d, "shop", &[left("old")]).is_err());
            std::fs::remove_file(&disk).unwrap();
        }
    }

    #[test]
    fn only_what_the_store_calls_deleted_goes() {
        let dir = tempfile::tempdir().unwrap();
        claim(dir.path(), &plane("new", "starting"), true).unwrap();
        assert!(may_delete(dir.path(), "shop", &[left("old")]).is_err());
        may_delete(dir.path(), "shop", &[left("old"), left("new")]).unwrap();
        unclaim(dir.path(), "shop").unwrap();
        may_delete(dir.path(), "shop", &[left("old")]).unwrap();
    }

    #[test]
    fn what_nobody_knows_is_listed() {
        let dir = tempfile::tempdir().unwrap();
        claim(dir.path(), &plane("m", "starting"), true).unwrap();
        assert!(unknown(dir.path(), |p| p == "shop").is_empty());
        assert_eq!(unknown(dir.path(), |_| false), [marker(dir.path(), "shop")]);
    }
}

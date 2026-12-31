//! Where a VM's files are, by its role. **Everything that names one of these directories for a VM
//! asks here.**
//!
//! A mail VM's are all under `<data-dir>/mail/`, where no server from before the role looks: such a
//! server takes `shop.mail` for a project it doesn't know, and at its start it deletes the disk,
//! snapshots, image and `run/` directory (with it the record of a VM still running) of those.

use crate::vm_role::{VmRole, split_vm_id, vm_id};
use std::path::{Path, PathBuf};

/// The directory the others are in, for VMs of `role`.
pub fn root(data_dir: &Path, role: VmRole) -> PathBuf {
    match role {
        VmRole::App | VmRole::Db => data_dir.to_path_buf(),
        VmRole::Mail => data_dir.join("mail"),
    }
}

/// Each [`root`] once.
pub fn roots(data_dir: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<_> = VmRole::ALL.iter().map(|r| root(data_dir, *r)).collect();
    roots.dedup();
    roots
}

fn root_of(data_dir: &Path, vm_id: &str) -> PathBuf {
    root(data_dir, split_vm_id(vm_id).1)
}

/// The data disks of VMs of `role`.
pub fn data_disks(data_dir: &Path, role: VmRole) -> PathBuf {
    root(data_dir, role).join("data-disks")
}

/// The runtime directory `<run>/<vm id>/` is in: console log, re-adoption record.
pub fn run(data_dir: &Path, vm_id: &str) -> PathBuf {
    root_of(data_dir, vm_id).join("run")
}

/// Every snapshot of one VM.
pub fn snapshots(data_dir: &Path, vm_id: &str) -> PathBuf {
    root_of(data_dir, vm_id).join("snapshots").join(vm_id)
}

/// The metadata image one VM boots.
pub fn metadata_image(data_dir: &Path, vm_id: &str) -> PathBuf {
    root_of(data_dir, vm_id)
        .join("content-images")
        .join(format!("{vm_id}.ext4"))
}

/// The metadata image of each VM a project may have, whether or not there is one, and the one its mail
/// VM goes back to if an upgrade fails: it names the layers of the version before.
pub fn metadata_images(data_dir: &Path, project_id: &str) -> impl Iterator<Item = PathBuf> {
    let mail = metadata_image(data_dir, &vm_id(project_id, VmRole::Mail));
    VmRole::ALL
        .iter()
        .map(move |role| metadata_image(data_dir, &vm_id(project_id, *role)))
        .chain([kept(&mail)])
}

/// Where the mail VM's disk or image `of` from before an upgrade is kept, beside it
/// (docs/managed-mailboxes-design.md §3.6).
pub fn kept(of: &Path) -> PathBuf {
    with_suffix(of, ".old")
}

/// The same while it is being made.
pub fn kept_part(of: &Path) -> PathBuf {
    with_suffix(of, ".old.part")
}

/// Beside the mail VM's `disk`: it is a version's that passed its checks, so nothing may be put back
/// over it, whatever a control store restored from a backup says.
pub fn proven(disk: &Path) -> PathBuf {
    with_suffix(disk, ".proven")
}

fn with_suffix(of: &Path, suffix: &str) -> PathBuf {
    let mut path = of.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

/// The chroots of the jails of VMs of `role`, and of nothing else: a chroot is named by its project
/// alone, and a project has a VM of each.
pub fn jails(data_dir: &Path, role: VmRole) -> PathBuf {
    let jails = root(data_dir, role).join("jail");
    match role {
        VmRole::App => jails.join("app"),
        VmRole::Db => jails.join("db"),
        VmRole::Mail => jails,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_and_its_database_stay_where_they_were_and_mail_is_apart() {
        let d = Path::new("/d");
        for (id, root) in [("shop", "/d"), ("shop.db", "/d"), ("shop.mail", "/d/mail")] {
            let at = |rest: String| PathBuf::from(format!("{root}/{rest}"));
            assert_eq!(run(d, id), at("run".into()));
            assert_eq!(snapshots(d, id), at(format!("snapshots/{id}")));
            assert_eq!(
                metadata_image(d, id),
                at(format!("content-images/{id}.ext4"))
            );
            assert_eq!(data_disks(d, split_vm_id(id).1), at("data-disks".into()));
        }
        let jails: Vec<_> = VmRole::ALL.iter().map(|role| jails(d, *role)).collect();
        let want = ["/d/jail/app", "/d/jail/db", "/d/mail/jail"].map(PathBuf::from);
        assert_eq!(jails, want);
        // A project may be called `mail`.
        assert_eq!(run(d, "mail"), Path::new("/d/run"));
        assert_eq!(roots(d), [PathBuf::from("/d"), "/d/mail".into()]);
        assert_eq!(metadata_images(d, "shop").count(), VmRole::ALL.len() + 1);
        let kept = Path::new("/d/mail/content-images/shop.mail.ext4.old");
        assert!(metadata_images(d, "shop").any(|i| i == kept));
    }
}

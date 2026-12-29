//! Whether the host has room for a mail disk.

use super::places;
use anyhow::{Context, Result, ensure};
use jkbase_common::storage;
use jkbase_substrate::fs_room::statvfs_free_bytes;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Left free on the host's filesystem whatever a mail disk wants.
const KEEP_FREE: u64 = 10 << 30;

/// `Err` says why if a disk can't get `more_mib`: every byte promised to a data disk counts as used.
pub(super) fn room_for(data_dir: &Path, more_mib: u64) -> Result<()> {
    room_beside(data_dir, more_mib, 0)
}

fn room_beside(data_dir: &Path, more_mib: u64, others_mib: u64) -> Result<()> {
    if more_mib == 0 {
        return Ok(());
    }
    let promised = storage::data_disks_unallocated_bytes(data_dir)?;
    let promised = promised.saturating_add(others_mib.saturating_mul(1 << 20));
    enough(statvfs_free_bytes(data_dir)?, promised, more_mib)
}

fn enough(free: u64, promised: u64, more_mib: u64) -> Result<()> {
    let room = free.saturating_sub(promised).saturating_sub(KEEP_FREE) >> 20;
    ensure!(
        more_mib <= room,
        "not enough room on the host: the mail disk needs {more_mib} MiB more, {room} are left"
    );
    Ok(())
}

/// The sizes of disks about to be made or grown, by project: until the file has its size nothing on
/// the host tells of it, and the next one would be given the same room.
#[derive(Default)]
pub(super) struct Room(Mutex<HashMap<File, u64>>);

/// A project's disk, or the copy of it that an upgrade makes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum File {
    Disk(String),
    Copy(String),
}

impl File {
    fn mib(&self, data_dir: &Path) -> Result<Option<u64>> {
        match self {
            Self::Disk(project) => places::disk_mib(data_dir, project),
            Self::Copy(project) => places::copy_mib(data_dir, project),
        }
    }
}

/// Kept until the VM is up or isn't.
pub(super) struct Reserved(Arc<Room>, File);

impl Room {
    /// Room for `project`'s disk of `mib`, what it has already included.
    pub(super) fn reserve(
        self: &Arc<Self>,
        data_dir: &Path,
        project: &str,
        mib: u64,
    ) -> Result<Reserved> {
        self.reserve_file(data_dir, File::Disk(project.into()), mib)
    }

    /// Room for a copy of `project`'s disk. In full, for the disk may fill while it is copied, and
    /// to the host a disk is what it may become.
    pub(super) fn reserve_copy(
        self: &Arc<Self>,
        data_dir: &Path,
        project: &str,
    ) -> Result<Reserved> {
        let disk = places::disk_mib(data_dir, project)?;
        let mib = disk.context("the mail disk is missing")?.saturating_add(1);
        self.reserve_file(data_dir, File::Copy(project.into()), mib)
    }

    #[cfg(test)]
    pub(super) fn holds_a_copy_of(&self, project: &str) -> bool {
        let held = self.0.lock().unwrap();
        held.contains_key(&File::Copy(project.into()))
    }

    fn reserve_file(self: &Arc<Self>, data_dir: &Path, file: File, mib: u64) -> Result<Reserved> {
        // What can't be asked counts in full.
        let lacks = |file: &File, mib: u64| {
            let has = file.mib(data_dir).ok().flatten();
            mib.saturating_sub(has.unwrap_or(0))
        };
        let mut reserved = self.0.lock().unwrap();
        let others = reserved.iter().filter(|(f, _)| **f != file);
        let others = others.fold(0u64, |sum, (f, mib)| sum.saturating_add(lacks(f, *mib)));
        room_beside(data_dir, lacks(&file, mib), others)?;
        reserved.insert(file.clone(), mib);
        Ok(Reserved(self.clone(), file))
    }
}

impl Drop for Reserved {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().remove(&self.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm_identity::VmRole;
    use jkbase_common::vm_paths;

    #[test]
    fn promised_bytes_and_a_reserve_arent_room() {
        assert!(enough(KEEP_FREE + (5 << 20), 0, 5).is_ok());
        assert!(enough(KEEP_FREE + (5 << 20), 0, 6).is_err());
        assert!(enough(KEEP_FREE + (5 << 20), 1 << 20, 5).is_err());
    }

    /// Two first boots at once: the second one hears of the first one's disk before it is there.
    #[test]
    fn the_same_room_isnt_given_twice() {
        let dir = tempfile::tempdir().unwrap();
        let room = Arc::new(Room::default());
        // More than any host has, taken without the question.
        let huge = 1u64 << 40;
        room.0
            .lock()
            .unwrap()
            .insert(File::Disk("big".into()), huge);
        let refused = room.reserve(dir.path(), "shop", 1).err().unwrap();
        assert!(refused.to_string().contains("not enough room"), "{refused}");
        drop(Reserved(room.clone(), File::Disk("big".into())));
        assert!(room.0.lock().unwrap().is_empty());

        // One that asks for nothing more is never refused, and is on the list while it lasts.
        let disks = vm_paths::data_disks(dir.path(), VmRole::Mail);
        std::fs::create_dir_all(&disks).unwrap();
        let disk = std::fs::File::create(disks.join("shop.mail.img")).unwrap();
        disk.set_len(4 << 20).unwrap();
        room.0
            .lock()
            .unwrap()
            .insert(File::Disk("big".into()), huge);
        let held = room.reserve(dir.path(), "shop", 4).unwrap();
        assert_eq!(
            room.0.lock().unwrap().get(&File::Disk("shop".into())),
            Some(&4)
        );
        drop(held);
        assert_eq!(room.0.lock().unwrap().len(), 1);
    }

    /// A first boot of another project hears of the copy, until its file says so itself.
    #[test]
    fn a_copy_takes_room_beside_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let room = Arc::new(Room::default());
        assert!(room.reserve_copy(dir.path(), "shop").is_err(), "no disk");
        let disk = places::disk(dir.path(), "shop");
        std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
        let sized = |path: &Path, len| std::fs::File::create(path).unwrap().set_len(len).unwrap();
        sized(&disk, 4 << 20);
        let held = room.reserve_copy(dir.path(), "shop").unwrap();
        let copy = File::Copy("shop".into());
        assert_eq!(room.0.lock().unwrap().get(&copy), Some(&5));
        drop(room.reserve(dir.path(), "shop", 4).unwrap());
        assert_eq!(room.0.lock().unwrap().len(), 1, "each its own");
        room.0.lock().unwrap().insert(copy, 1 << 40);
        assert!(room.reserve(dir.path(), "blog", 1).is_err());
        sized(&vm_paths::kept_part(&disk), 1 << 40);
        assert_eq!(places::copy_mib(dir.path(), "shop").unwrap(), Some(1 << 20));
        drop(held);
        assert!(room.0.lock().unwrap().is_empty());
        // As large as no host is.
        sized(&disk, 1 << 42);
        let refused = room.reserve_copy(dir.path(), "shop").err().unwrap();
        assert!(refused.to_string().contains("not enough room"), "{refused}");
    }
}

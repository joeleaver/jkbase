//! Whether the host has room for a mail disk.

use super::places;
use crate::build_disk_budget::statvfs_free_bytes;
use anyhow::{Result, ensure};
use jkbase_common::storage;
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
pub(super) struct Room(Mutex<HashMap<String, u64>>);

/// Kept until the VM is up or isn't.
pub(super) struct Reserved(Arc<Room>, String);

impl Room {
    /// Room for `project`'s disk of `mib`, what it has already included.
    pub(super) fn reserve(
        self: &Arc<Self>,
        data_dir: &Path,
        project: &str,
        mib: u64,
    ) -> Result<Reserved> {
        // What can't be asked counts in full.
        let lacks = |project: &str, mib: u64| {
            let has = places::disk_mib(data_dir, project).ok().flatten();
            mib.saturating_sub(has.unwrap_or(0))
        };
        let mut reserved = self.0.lock().unwrap();
        let others = reserved.iter().filter(|(p, _)| *p != project);
        let others = others.fold(0u64, |sum, (p, mib)| sum.saturating_add(lacks(p, *mib)));
        room_beside(data_dir, lacks(project, mib), others)?;
        reserved.insert(project.into(), mib);
        Ok(Reserved(self.clone(), project.into()))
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
        room.0.lock().unwrap().insert("big".into(), huge);
        let refused = room.reserve(dir.path(), "shop", 1).err().unwrap();
        assert!(refused.to_string().contains("not enough room"), "{refused}");
        drop(Reserved(room.clone(), "big".into()));
        assert!(room.0.lock().unwrap().is_empty());

        // One that asks for nothing more is never refused, and is on the list while it lasts.
        let disks = vm_paths::data_disks(dir.path(), VmRole::Mail);
        std::fs::create_dir_all(&disks).unwrap();
        let disk = std::fs::File::create(disks.join("shop.mail.img")).unwrap();
        disk.set_len(4 << 20).unwrap();
        room.0.lock().unwrap().insert("big".into(), huge);
        let held = room.reserve(dir.path(), "shop", 4).unwrap();
        assert_eq!(room.0.lock().unwrap().get("shop"), Some(&4));
        drop(held);
        assert_eq!(room.0.lock().unwrap().len(), 1);
    }
}

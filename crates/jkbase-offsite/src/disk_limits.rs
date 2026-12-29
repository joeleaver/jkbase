//! What a copy of a data disk may take: time, bytes a second, and room ([`super::disk_copy`]).

use super::disk_copy::Disk;
use super::disk_read::Ended;
use anyhow::Result;
use jkbase_pace::ReadLimit;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A file system's room, as an unprivileged writer has it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FsRoom {
    /// Which file system.
    pub(crate) dev: u64,
    pub(crate) total: u64,
    pub(crate) free: u64,
}

pub(crate) type Room = Arc<dyn Fn(&Path) -> std::io::Result<FsRoom> + Send + Sync>;

/// The room where `path` is, or will be.
pub(super) fn room_at(path: &Path) -> std::io::Result<FsRoom> {
    use jkbase_substrate::fs_room::{blocks_to_bytes, statvfs};
    let there = path.ancestors().find(|p| p.exists()).unwrap_or(path);
    let st = statvfs(there)?;
    Ok(FsRoom {
        dev: std::fs::metadata(there)?.dev(),
        total: blocks_to_bytes(st.f_blocks, st.f_frsize)?,
        free: blocks_to_bytes(st.f_bavail, st.f_frsize)?,
    })
}

/// What a copy may take. Shared by all copies, `pace` above all.
#[derive(Clone)]
pub(crate) struct DiskLimits {
    /// Not the job's read limit: at 5 MB/s a snapshot of 8 GB would live for half an hour.
    pub(crate) pace: ReadLimit,
    /// Longest a disk is read, and so how much it may have in use ([`Self::readable`]).
    pub(crate) reading: Duration,
    /// How long past that a read hanging in the kernel is waited for before its snapshot is ended
    /// under it, which fails the read.
    pub(crate) hanging: Duration,
    /// Longest one copy makes way for other apps' memory snapshots.
    pub(crate) others: Duration,
    /// How often a copy looks whether it is still wanted.
    pub(crate) ask_every: Duration,
    /// Between two tries at a freeze.
    pub(crate) freeze_again: Duration,
    /// How long a disk waits after an upload that was begun and failed. It has only
    /// [`DISK_COPIES_PER_DAY`](super::disk_copy::DISK_COPIES_PER_DAY): tried again within minutes,
    /// one short outage at the provider would use up both, and with them the next night.
    pub(crate) send_again: Duration,
    /// Bytes read between two looks at the room left.
    pub(crate) look_every: u64,
    /// Most bytes a disk has in use to be one of the small ones ([`super::disk_round`]).
    pub(crate) small: u64,
    /// What a turn may take before it is charged for, upload included: as long as a disk may be read.
    pub(crate) turn: Duration,
    pub(crate) room: Room,
}

impl Default for DiskLimits {
    fn default() -> Self {
        Self {
            pace: ReadLimit::bytes_per_sec(30_000_000),
            reading: Duration::from_secs(15 * 60),
            hanging: Duration::from_secs(30),
            others: Duration::from_secs(2 * 60),
            ask_every: Duration::from_secs(5),
            freeze_again: Duration::from_secs(2),
            send_again: Duration::from_secs(4 * 60 * 60),
            look_every: 256 << 20,
            small: 2_000_000_000,
            turn: Duration::from_secs(15 * 60),
            room: Arc::new(room_at),
        }
    }
}

impl DiskLimits {
    /// The most a disk may have in use to be copied at all: what is read at `pace` in `reading`.
    pub(crate) fn readable(&self) -> Option<u64> {
        let bytes = u128::from(self.pace.rate()?) * self.reading.as_nanos() / 1_000_000_000;
        Some(u64::try_from(bytes).unwrap_or(u64::MAX))
    }

    /// Refuse a disk whose reading couldn't end in time, before its app pays for a snapshot.
    pub(super) fn check_size(&self, disk: &Disk) -> Result<()> {
        match self.readable() {
            Some(most) if disk.allocated > most => Err(anyhow::Error::new(Ended::TooBig).context(
                format!("{} bytes are in use, of at most {most}", disk.allocated),
            )),
            _ => Ok(()),
        }
    }
}

/// Refuse a copy that wouldn't leave a fifth of each file system it writes to free.
pub(super) fn check_room(room: &Room, disk: &Disk, work_dir: &Path) -> Result<()> {
    let (areas, work) = (room(&disk.areas)?, room(work_dir)?);
    // The other lane's sealed file, on its way, is there in full and so not free.
    // What doesn't compress takes up as much sealed.
    let needs = match areas.dev == work.dev {
        true => vec![(areas, disk.area_bytes.saturating_add(disk.allocated))],
        false => vec![(areas, disk.area_bytes), (work, disk.allocated)],
    };
    for (fs, need) in needs {
        if fs.free.saturating_sub(need) < fs.total / 5 {
            return Err(anyhow::Error::new(Ended::NoRoom).context(format!(
                "{} bytes are free of {}, and it may take {need}",
                fs.free, fs.total
            )));
        }
    }
    Ok(())
}

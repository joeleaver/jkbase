//! One copy of an app's data disk, from the space check to its record. Whose disk, and when, is
//! [`super::disk_round`]'s; the devices are behind [`Devices`]. Design: docs/disk-backups-design.md.
//!
//! **The order** (P0-OFF-1, P0-KEY-1 and P0-DISK-3):
//!
//! 1. The project's data key, confirmed off-host; the item, `None` once backups are off; today's
//!    allowance.
//! 2. A disk **unchanged** since its last copy gets a new record of the same file, if the provider
//!    still holds that: nothing is frozen, read or sent. Only a copy of a sleeping app can say what
//!    unchanged is ([`Stamp`]).
//! 3. No other snapshot in place, and room for this one with a fifth of the disk still free.
//! 4. Freeze, read and seal to a temp file ([`super::disk_read`]), ask whether what was read was
//!    exact, and end the snapshot. **Only then upload**: the snapshot lives for the reading, never
//!    for the network.
//! 5. The provider must hold the file, or it is sent once more; then the record, then its row, with
//!    what the disk takes up, which it is billed on.
//!
//! - **Whatever stops it, nothing is left**: the snapshot is ended before anything else is decided,
//!   the temp file goes when dropped, and without a record there is no copy. Dropped at an await it
//!   is the same, by [`Hold`]'s own drop.
//! - **The item is asked for again** while the disk is read, after that, and before the record: one
//!   retired meanwhile (switched off, or the project deleted) ends the copy, and that is no failure.
//!   It also is what tells the project's disk from another's: a slug registered anew has another
//!   item, so nothing read from its disk is ever recorded for the one before (P0-KEY-2).
//! - **A copy that is exact is kept even if ending its snapshot failed**: the sweeper goes on with
//!   that, and the next copy waits for it.

use super::copy_job::catalogue_file;
use super::disk_read::{DiskReader, Ended};
use super::part_lists::file_ref;
use super::worker::{Worker, now_unix};
use anyhow::{Context, Result, bail};
use futures_util::future::BoxFuture;
use jkbase_backup::{CopyRecord, FileRef, FileRole, ItemId, ItemKind, SealedFile};
use jkbase_control::store::{CopySchedule, Project, SentObject};
use jkbase_objectstore::SentSegment;
use jkbase_pace::ReadLimit;
use jkbase_seal::{DataKey, Encoding};
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{error, info, warn};

/// Copies a day per disk (one nightly, one after a bad one), and per tenant that many per live one.
const DISK_COPIES_PER_DAY: usize = 2;
/// Tries at a freeze that failed only because somebody held a device for a moment. Each is a pause
/// of the app.
const FREEZE_TRIES: usize = 3;

/// The devices of disk copies, and the VMs on them. All of it is asked for on the job's own thread,
/// which runs at the lowest priority: **an implementation does its work elsewhere**, above all what
/// happens while a VM is paused.
///
/// Every call must end by itself, whatever the guest does: a lane waits for it. A future dropped is
/// a caller gone; what it began is undone or finished without it.
pub(crate) trait Devices: Send + Sync + 'static {
    /// The project's app disk; `None` if it has none.
    fn disk<'a>(&'a self, pid: &'a str) -> BoxFuture<'a, Result<Option<Disk>>>;

    /// Whether the disk is as it was at `stamp`: asked under the VM's lock, no loop is on the image
    /// and its [`Stamp`] is the same. `false` for a running app.
    fn unchanged<'a>(&'a self, pid: &'a str, stamp: Stamp) -> BoxFuture<'a, Result<bool>>;

    /// Whether any snapshot is in place, of whichever app, left over ones included.
    fn occupied(&self) -> BoxFuture<'_, Result<bool>>;

    /// Freeze `pid`'s disk as it is at one moment, and let the app run on. Refused, all is as before:
    /// the VM writes to its disk as it did, nothing is left of the snapshot, or the sweeper has it.
    fn freeze<'a>(&'a self, pid: &'a str) -> BoxFuture<'a, Result<Frozen, NotFrozen>>;

    /// Whose memory snapshot is being written now, `pid`'s own first. Asked before each chunk read,
    /// from a blocking thread: it must neither wait nor take the platform's lock.
    fn memory_snapshot(&self, pid: &str) -> Option<Whose>;
}

/// An app's data disk, by the host's file system alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Disk {
    /// Allocated bytes, as `jkbase_common::storage::app_disk_bytes` has them: what a copy is billed
    /// on.
    pub(crate) allocated: u64,
    /// What a snapshot of it allocates at once, and under which directory.
    pub(crate) area_bytes: u64,
    pub(crate) areas: PathBuf,
}

/// A disk as it was at one moment.
pub(crate) struct Frozen {
    /// The image, opened to read: for its file map and size, never its bytes.
    pub(crate) image: File,
    /// The frozen device, opened with `O_DIRECT`. As long as the image.
    pub(crate) view: File,
    /// For an app that slept: the image's stamp, taken under the VM's lock before anything was put
    /// on it.
    pub(crate) asleep: Option<Stamp>,
    pub(crate) hold: Box<dyn Hold>,
}

/// Keeps a snapshot in place. **Dropped, it must end it all the same**, in its own time and without
/// the job's thread: a copy can be dropped at any await.
pub(crate) trait Hold: Send {
    /// Asked once `view` is read and closed, before anything read is used: was it exactly the disk at
    /// that moment? An error if it wasn't, or can't be told.
    fn still_exact(&self) -> BoxFuture<'_, Result<()>>;

    /// End the snapshot, bring the app back to its plain loop and remove what was made for it. By then
    /// `image` and `view` are closed, but for a read that hangs in the kernel. An error means the
    /// sweeper goes on with it.
    fn end(self: Box<Self>) -> BoxFuture<'static, Result<()>>;
}

/// Why a disk couldn't be frozen.
#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the devices themselves, `disk_copier`, come next")
)]
pub(crate) enum NotFrozen {
    /// There is no such disk any more.
    NoDisk,
    /// The server is going down.
    Stopping,
    /// Somebody held a device for a moment (udev looks at every new one): worth another try now.
    Briefly(anyhow::Error),
    Failed(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the devices themselves, `disk_copier`, come next")
)]
pub(crate) enum Whose {
    Own,
    Others,
}

/// Which file an image is and when it was last written to. The change time is there because the other
/// can be set back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    file: (u64, u64),
    len: u64,
    written: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    pub(crate) fn of(md: &Metadata) -> Self {
        Self {
            file: (md.dev(), md.ino()),
            len: md.len(),
            written: (md.mtime(), md.mtime_nsec()),
            changed: (md.ctime(), md.ctime_nsec()),
        }
    }
}

/// What an item's last copy was of, if it was of a sleeping app. In memory: after a restart each disk
/// is copied whole once.
#[derive(Debug, Clone)]
pub(super) struct Stamped {
    stamp: Stamp,
    /// The file it was sent as: a copy recorded since, of whatever, is another.
    file_id: String,
}

pub(super) type Stamps = HashMap<ItemId, Stamped>;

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
fn room_at(path: &Path) -> std::io::Result<FsRoom> {
    use crate::build_disk_budget::{blocks_to_bytes, statvfs};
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
    /// Longest a disk is read: at 30 MB/s one with some 27 GB in use, less if it makes way.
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
    /// Bytes read between two looks at the room left.
    pub(crate) look_every: u64,
    /// What a turn may take before it is charged for: as long as a disk may be read.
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
            look_every: 256 << 20,
            turn: Duration::from_secs(15 * 60),
            room: Arc::new(room_at),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Copied,
    /// Unchanged: recorded again, nothing sent.
    Repeated,
    /// Nothing went wrong and nothing was copied.
    Skipped(Skip),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Skip {
    /// Backups were turned off, or the project deleted.
    Off,
    NoDisk,
    /// Today's copies were sent.
    Allowance,
    /// Another snapshot is in place.
    Occupied,
    /// The server is going down.
    Stopping,
}

/// Refuse a copy that wouldn't leave a fifth of each file system it writes to free.
fn check_room(room: &Room, disk: &Disk, work_dir: &Path) -> Result<()> {
    let (areas, work) = (room(&disk.areas)?, room(work_dir)?);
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

/// What one copy is of.
struct Of<'a> {
    pid: &'a str,
    item: ItemId,
    /// Read before the copy began, as the space it needs was.
    disk: Disk,
}

impl Worker {
    /// Copy the disk of `project`, whose backups are on as `item` (module docs).
    pub(super) async fn copy_disk(
        &self,
        devices: &Arc<dyn Devices>,
        limits: &DiskLimits,
        project: &Project,
        item: ItemId,
        stamps: &mut Stamps,
    ) -> Result<Outcome> {
        let done = self
            .try_copy_disk(devices, limits, project, item, stamps)
            .await;
        match done {
            // Whatever failed, it did because the project or its disk is going, or no longer matters.
            Err(e) if !self.is_on(&item).unwrap_or(true) => {
                info!(project = %project.id, error = %format!("{e:#}"),
                    "off-host disk copy ended: its backups were turned off");
                Ok(Outcome::Skipped(Skip::Off))
            }
            done => done,
        }
    }

    async fn try_copy_disk(
        &self,
        devices: &Arc<dyn Devices>,
        limits: &DiskLimits,
        project: &Project,
        item: ItemId,
        stamps: &mut Stamps,
    ) -> Result<Outcome> {
        let pid = project.id.as_str();
        let skip = |why| Ok(Outcome::Skipped(why));
        let Some(generation) = project.generation.as_deref() else {
            return skip(Skip::Off);
        };
        let disk = devices.disk(pid).await.context("looking at the disk")?;
        let Some(disk) = disk else {
            return skip(Skip::NoDisk);
        };
        let key = self.sealing_key(pid, generation).await?;
        if self.store.disk_backup_item(pid, generation)? != Some(item) {
            return skip(Skip::Off);
        }
        // Live a moment ago: its retire note, if it is turned off now, waits for this copy.
        let _until_recorded = self.in_flight(item);
        if !(self.store).may_send_backup_copy(&item, DISK_COPIES_PER_DAY)? {
            return skip(Skip::Allowance);
        }
        let of = Of { pid, item, disk };
        if let Some(outcome) = self.repeat(devices, &of, &key, stamps).await? {
            return Ok(outcome);
        }
        check_room(&limits.room, &of.disk, &self.setup.work_dir)?;
        let (taken_unix, frozen) = match self.freeze(devices, limits, pid).await? {
            Ok(frozen) => frozen,
            Err(why) => return skip(why),
        };
        let (sealed, stamp) = self
            .read_frozen(devices, limits, &of, &key, frozen)
            .await
            .context("reading the disk")?;
        if !self.is_on(&item)? {
            return skip(Skip::Off);
        }
        let file = self.upload_disk(&sealed).await?;
        drop(sealed);
        let file_id = file.id.to_hex();
        if !self.record_disk(&of, taken_unix, file).await? {
            return skip(Skip::Off);
        }
        match stamp {
            Some(stamp) => stamps.insert(item, Stamped { stamp, file_id }),
            None => stamps.remove(&item),
        };
        Ok(Outcome::Copied)
    }

    /// Whether `item` is live: its project is there and its backups are on.
    fn is_on(&self, item: &ItemId) -> Result<bool> {
        let row = self.store.get_backup_item(item)?;
        Ok(row.is_some_and(|r| r.retired_unix.is_none()))
    }

    /// Record the last copy's file again if the disk is as it was then; `None` if it must be copied.
    async fn repeat(
        &self,
        devices: &Arc<dyn Devices>,
        of: &Of<'_>,
        key: &DataKey,
        stamps: &Stamps,
    ) -> Result<Option<Outcome>> {
        let now = now_unix();
        let Some(stamped) = stamps.get(&of.item) else {
            return Ok(None);
        };
        let nightly = Some(CopySchedule::Nightly);
        let last = self.store.latest_backup_copy(&of.item, nightly, now)?;
        // Found bad, or not there: only the disk itself makes another.
        let last = last.filter(|c| c.unfit_since().is_none());
        let Some(main) = last.and_then(|c| c.main) else {
            return Ok(None);
        };
        if main.file_id != stamped.file_id {
            return Ok(None);
        }
        let asked = devices.unchanged(of.pid, stamped.stamp).await;
        if !asked.context("asking whether the disk changed")? {
            return Ok(None);
        }
        let sent = SentSegment {
            file_id: main.file_id,
            version_id: main.version_id,
            sealed_size: main.sealed_size,
            sealed_sha256: main.sealed_sha256,
            inner_size: main.inner_size,
            encoding: main.encoding,
            data_size: main.data_size,
            data_sha256: main.data_sha256,
            list: None,
        };
        let file = file_ref(key, &sent, FileRole::Main)?;
        if !self.holds(&file).await? {
            warn!(project = %of.pid, item = %of.item,
                "off-host disk copy: the provider doesn't hold the last copy's file; copied whole");
            return Ok(None);
        }
        Ok(Some(match self.record_disk(of, now, file).await? {
            true => Outcome::Repeated,
            false => Outcome::Skipped(Skip::Off),
        }))
    }

    /// Freeze the disk, and when at the latest that was. Tried again at once if a device was only held
    /// for a moment, but never beside another snapshot, one of its own included.
    async fn freeze(
        &self,
        devices: &Arc<dyn Devices>,
        limits: &DiskLimits,
        pid: &str,
    ) -> Result<Result<(u64, Frozen), Skip>> {
        let mut tries = 1;
        loop {
            let occupied = devices.occupied().await;
            if occupied.context("looking for other snapshots")? {
                return Ok(Err(Skip::Occupied));
            }
            // Before, not after: a copy never says it holds more than it does.
            let taken_unix = now_unix();
            match devices.freeze(pid).await {
                Ok(frozen) => return Ok(Ok((taken_unix, frozen))),
                Err(NotFrozen::NoDisk) => return Ok(Err(Skip::NoDisk)),
                Err(NotFrozen::Stopping) => return Ok(Err(Skip::Stopping)),
                Err(NotFrozen::Briefly(e)) if tries < FREEZE_TRIES => {
                    info!(project = %pid, error = %format!("{e:#}"),
                        "off-host disk copy: a device was held; trying again");
                }
                Err(NotFrozen::Briefly(e) | NotFrozen::Failed(e)) => {
                    return Err(e.context("freezing the disk"));
                }
            }
            tries += 1;
            sleep(limits.freeze_again).await;
        }
    }

    /// Read and seal `frozen`, and end its snapshot whatever comes of that. With the file, the stamp
    /// of a disk that slept all through it.
    async fn read_frozen(
        &self,
        devices: &Arc<dyn Devices>,
        limits: &DiskLimits,
        of: &Of<'_>,
        key: &DataKey,
        frozen: Frozen,
    ) -> Result<(SealedFile, Option<Stamp>)> {
        let Frozen {
            image,
            view,
            asleep,
            hold,
        } = frozen;
        let read = async {
            let after = image.try_clone()?;
            let sealed = self
                .seal_disk(devices, limits, of, key, (image, view))
                .await?;
            // Written to since by an app that woke: this copy is exact, but the disk has gone on.
            let now = Stamp::of(&after.metadata()?);
            Ok::<_, anyhow::Error>((sealed, asleep.filter(|before| *before == now)))
        };
        let mut read = read.await;
        if read.is_ok()
            && let Err(e) = hold.still_exact().await
        {
            read = Err(e.context("what was read may not be the disk as it was at one moment"));
        }
        if let Err(e) = hold.end().await {
            error!(project = %of.pid, error = %format!("{e:#}"),
                "off-host disk copy: its snapshot couldn't be ended; the sweeper goes on with it");
        }
        read
    }

    /// Seal what [`DiskReader`] reads, asking meanwhile whether the copy is still wanted. When this
    /// returns the device is closed, unless a read of it hangs in the kernel.
    async fn seal_disk(
        &self,
        devices: &Arc<dyn Devices>,
        limits: &DiskLimits,
        of: &Of<'_>,
        key: &DataKey,
        files: (File, File),
    ) -> Result<SealedFile> {
        let places = [of.disk.areas.clone(), self.setup.work_dir.clone()];
        let (reader, wanted) = DiskReader::new(of.pid, files, devices.clone(), limits, places)?;
        let (len, sender) = (reader.len(), &self.setup.sender);
        let mut sealing = std::pin::pin!(sender.seal_source(key, reader, len, Encoding::Zstd));
        let hangs = Instant::now() + limits.reading + limits.hanging;
        loop {
            tokio::select! {
                sealed = &mut sealing => {
                    return sealed.map_err(|e| match Ended::of(&e) {
                        Some(why) => why.into(),
                        None => e.into(),
                    });
                }
                () = sleep_until(hangs) => bail!("a read of the frozen device hangs"),
                () = sleep(limits.ask_every) => {
                    // Can't tell: asked again before anything is sent.
                    if !self.is_on(&of.item).unwrap_or(true) {
                        wanted.no_more();
                    }
                }
            }
        }
    }

    async fn holds(&self, file: &FileRef) -> Result<bool> {
        let sender = &self.setup.sender;
        let missing = sender.check_present(std::slice::from_ref(file)).await?;
        Ok(missing.is_empty())
    }

    /// Send the sealed disk until the provider holds that exact version: once more if it doesn't, and
    /// then no more.
    async fn upload_disk(&self, sealed: &SealedFile) -> Result<FileRef> {
        for _ in 0..2 {
            let sent = self.setup.sender.send_sealed(sealed, FileRole::Main).await;
            let file = sent.context("sending the disk")?;
            if self.holds(&file).await? {
                return Ok(file);
            }
        }
        bail!("the provider doesn't hold the file it just accepted")
    }

    /// The record, then its row. `false`, and neither, if backups were turned off meanwhile.
    async fn record_disk(&self, of: &Of<'_>, taken_unix: u64, file: FileRef) -> Result<bool> {
        if !self.is_on(&of.item)? {
            return Ok(false);
        }
        let main = catalogue_file(&file);
        let record = CopyRecord::new(of.item, ItemKind::Disk, taken_unix, vec![file])
            .owned_by(self.store.backup_item_owner(&of.item)?);
        let (name, put) = self.setup.sender.send_record(&record).await?;
        let sent = SentObject {
            name,
            version_id: put.version_id,
        };
        self.store
            .record_disk_copy(&of.item, sent, taken_unix, main, of.disk.allocated)?;
        Ok(true)
    }
}

#[cfg(test)]
#[path = "disk_copy_tests.rs"]
mod tests;

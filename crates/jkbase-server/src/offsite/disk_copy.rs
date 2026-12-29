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
//! 3. The lock both lanes share, held until the snapshot has ended, so there are never two. Under it:
//!    no snapshot left over, no more in use than can be read in time, and room with a fifth of the disk
//!    still free, all by what the disk takes up now.
//! 4. Freeze, read and seal to a temp file ([`super::disk_read`]), ask whether what was read was
//!    exact and the VM's guest was well after its move, and end the snapshot. **Only then upload**: the
//!    snapshot lives for the reading, never for the network.
//! 5. The provider must hold the file, or it is sent once more; then the record, then its row, with
//!    what the disk takes up, which it is billed on. **The upload counts against the allowance from its
//!    start**, whatever comes of it: turning backups off and on would else buy any number of them.
//!
//! - **Whatever stops it, nothing is left**: the snapshot is ended before anything else is decided,
//!   the temp file goes when dropped, and without a record there is no copy. Dropped at an await it
//!   is the same, by [`Hold`]'s own drop.
//! - **The item is asked for again** while the disk is read, while it is sent, and before the record: one
//!   retired meanwhile (switched off, or the project deleted) ends the copy, and that is no failure.
//!   It also is what tells the project's disk from another's: a slug registered anew has another
//!   item, so nothing read from its disk is ever recorded for the one before (P0-KEY-2).
//! - **A mail VM's disk** ([`ItemKind::Mail`]) is copied the same way under its VM's id, sealed with
//!   its project's key. Nothing is asked of the VM: it isn't trusted to say that its backup is good. Its
//!   item is its plane's; no figure to bill is kept; and in an upgrade, and in a restore until its steps
//!   are done, there is no copy: by the plane's row and by the mark beside the disk
//!   ([`Devices::being_restored`]). Both are asked before the freeze and after, as one may have begun
//!   while the VM's lock was waited for; what can't be told is a failure. A copy that is under way never
//!   meets a disk being placed: that is done with the server stopped, which cuts the copy off.
//! - **A copy that is exact is kept even if ending its snapshot failed**: the sweeper goes on with
//!   that, and the next copy waits for it.

use super::copy_job::catalogue_file;
use super::disk_limits::{DiskLimits, check_room};
use super::disk_read::{DiskReader, Ended};
use super::part_lists::file_ref;
use super::worker::{Worker, now_unix};
use crate::disk_health::moved::Refused;
use crate::vm_identity::{VmRole, vm_id};
use anyhow::{Context, Result, bail};
use futures_util::future::BoxFuture;
use jkbase_backup::{CopyRecord, FileRef, FileRole, ItemId, ItemKind, SealedFile};
use jkbase_control::store::{MAIL_DISK, MailboxPlane, Project, SentObject};
use jkbase_objectstore::SentSegment;
use jkbase_seal::{DataKey, Encoding};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{error, info, warn};

/// Copies a day per disk (one nightly, one after a bad one), and per tenant that many per live one.
/// Uploads begun count, so after two that failed a disk waits until the first is a day old. The second
/// is hours after the first ([`DiskLimits::send_again`]).
pub(super) const DISK_COPIES_PER_DAY: usize = 2;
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

    /// Whether the files beside the mail disk of `plane` say that it is being put back, or that steps
    /// after that are outstanding. An error if they can't be read, or name another plane.
    fn being_restored<'a>(&'a self, plane: &'a MailboxPlane) -> BoxFuture<'a, Result<bool>>;

    /// Whether the disk is as it was at `stamp`: asked under the VM's lock, no loop is on the image
    /// and its [`Stamp`] is the same. `false` for a running app.
    fn unchanged<'a>(&'a self, pid: &'a str, stamp: Stamp) -> BoxFuture<'a, Result<bool>>;

    /// The project whose snapshot is in place, if any is, left over ones included.
    fn occupied(&self) -> BoxFuture<'_, Result<Option<String>>>;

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

    /// Asked after [`Self::still_exact`]: was the VM's guest well after the move that the copy began
    /// with? An error if it wasn't, or can't be told in time. Whatever is said, the snapshot still ends:
    /// [`Self::end`] waits for the same, and no longer.
    fn guest_was_well(&self) -> BoxFuture<'_, Result<()>>;

    /// End the snapshot, bring the app back to its plain loop and remove what was made for it. By then
    /// `image` and `view` are closed, but for a read that hangs in the kernel. An error means the
    /// sweeper goes on with it.
    fn end(self: Box<Self>) -> BoxFuture<'static, Result<()>>;
}

/// Which part of a copy an error is of: the context it carries, for what its owner is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    /// Somebody else had the disk or a device of it, for longer than was waited.
    Held,
    Freeze,
    Read,
    /// The frozen view wasn't the disk at one moment any more. The disk isn't at fault.
    Exact,
    /// The file or its record, on the way to the provider.
    Send,
}

impl std::fmt::Display for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Held | Self::Freeze => "freezing the disk",
            Self::Read => "reading the disk",
            Self::Exact => "keeping the frozen view of the disk",
            Self::Send => "getting the copy off this server",
        })
    }
}

/// Why a disk couldn't be frozen.
#[derive(Debug)]
pub(crate) enum NotFrozen {
    /// There is no such disk any more.
    NoDisk,
    /// The server is going down.
    Stopping,
    /// Somebody held a device for a moment (udev looks at every new one): worth another try now.
    Briefly(anyhow::Error),
    /// Somebody else has the disk, or may have: a boot, a sleep, a deploy, a VM not proven dead.
    InUse(anyhow::Error),
    /// The VM runs and isn't to be moved for now. Its disk is as good as any.
    Refused(Refused),
    Failed(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// What the copies of both lanes share.
#[derive(Default)]
pub(super) struct Shared {
    pub(super) limits: DiskLimits,
    pub(super) stamps: RefCell<Stamps>,
    /// Held from the look for other snapshots until this one has ended, never while sending: a small
    /// disk waits for a big one's reading at most, and once a turn.
    pub(super) snapshot: Mutex<()>,
}

/// The turn a copy is made in.
#[derive(Default)]
pub(super) struct Turn {
    /// A disk with more in use by the time it is frozen isn't this lane's.
    pub(super) most: Option<u64>,
    /// How long it waited for the other lane's snapshot: not the owner's doing.
    pub(super) waited: Cell<Duration>,
    /// An upload was begun: a failure has used up one of the day's.
    pub(super) upload_begun: Cell<bool>,
    /// Whose snapshot it was, after [`Skip::Occupied`].
    pub(super) in_the_way: RefCell<Option<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Copied,
    /// Unchanged: recorded again, nothing sent.
    Repeated,
    /// Nothing went wrong and nothing was copied.
    Skipped(Skip),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Skip {
    /// Backups were turned off, or the project deleted.
    Off,
    NoDisk,
    /// Today's copies were sent.
    Allowance,
    /// Another snapshot is in place, and not the other lane's.
    Occupied,
    /// It has grown past what this lane copies ([`Turn::most`]).
    Grown,
    /// The server is going down.
    Stopping,
    /// The VM isn't to be moved for as long as it runs, or as the operator says.
    Refused(Refused),
    /// A mail disk that is half of one state and half of the next: its server's upgrade is under way, or
    /// its restore isn't through ([`MailboxPlane::disk_in_between`], [`Devices::being_restored`]).
    InBetween,
}

/// What one copy is of.
struct Of<'a> {
    /// The VM's id: for an app's, the project's.
    pid: &'a str,
    item: ItemId,
    kind: ItemKind,
    /// As it was just before the freeze, or at the start for one that is unchanged.
    disk: Disk,
}

impl Worker {
    /// Copy the disk of `project`, whose backups are on as `item` (module docs).
    pub(super) async fn copy_disk(
        &self,
        devices: &Arc<dyn Devices>,
        shared: &Shared,
        project: &Project,
        item: ItemId,
        turn: &Turn,
    ) -> Result<Outcome> {
        let done = self
            .try_copy_disk(devices, shared, project, item, turn)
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
        shared: &Shared,
        project: &Project,
        item: ItemId,
        turn: &Turn,
    ) -> Result<Outcome> {
        let limits = &shared.limits;
        let skip = |why| Ok(Outcome::Skipped(why));
        let Some(row) = self.store.get_backup_item(&item)? else {
            return skip(Skip::Off);
        };
        let vm = vm_id(
            &project.id,
            match row.kind {
                ItemKind::Mail => VmRole::Mail,
                _ => VmRole::App,
            },
        );
        let pid = vm.as_str();
        let Some(generation) = project.generation.as_deref() else {
            return skip(Skip::Off);
        };
        let disk = devices.disk(pid).await.context("looking at the disk")?;
        let Some(disk) = disk else {
            return skip(Skip::NoDisk);
        };
        let key = self.sealing_key(&project.id, generation).await?;
        let live = match row.what.strip_prefix(MAIL_DISK) {
            Some(mbx_id) if row.kind == ItemKind::Mail => {
                self.store.mail_disk_item(&project.id, mbx_id)?
            }
            _ => self.store.disk_backup_item(&project.id, generation)?,
        };
        if live != Some(item) {
            return skip(Skip::Off);
        }
        // Live a moment ago: its retire note, if it is turned off now, waits for this copy.
        let _until_recorded = self.in_flight(item);
        if !(self.store).may_send_backup_copy(&item, DISK_COPIES_PER_DAY)? {
            return skip(Skip::Allowance);
        }
        let in_between = async || -> Result<bool> {
            let plane = match row.kind {
                ItemKind::Mail => self.store.mailbox_plane(&project.id)?,
                _ => None,
            };
            let Some(plane) = plane else {
                return Ok(false);
            };
            let marked = || devices.being_restored(&plane);
            Ok(plane.disk_in_between()
                || marked().await.context("asking for the disk's restore")?)
        };
        if in_between().await? {
            return skip(Skip::InBetween);
        }
        let mut of = Of {
            pid,
            item,
            kind: row.kind,
            disk,
        };
        if let Some(outcome) = self.repeat(devices, &of, &key, &shared.stamps).await? {
            return Ok(outcome);
        }
        let asked = Instant::now();
        let one_snapshot = shared.snapshot.lock().await;
        turn.waited.set(asked.elapsed());
        // The key and that wait may have taken long.
        if !self.is_on(&item)? {
            return skip(Skip::Off);
        }
        let disk = devices.disk(pid).await.context("looking at the disk")?;
        let Some(disk) = disk else {
            return skip(Skip::NoDisk);
        };
        if turn.most.is_some_and(|most| disk.allocated > most) {
            return skip(Skip::Grown);
        }
        limits.check_size(&disk)?;
        of.disk = disk;
        let (taken_unix, frozen) = match self.freeze(devices, limits, &of, turn).await? {
            Ok(frozen) => frozen,
            Err(why) => return skip(why),
        };
        let asked = in_between().await;
        if !matches!(asked, Ok(false)) {
            let Frozen {
                image, view, hold, ..
            } = frozen;
            drop((image, view));
            if let Err(e) = hold.end().await {
                error!(project = %pid, error = %format!("{e:#}"),
                    "off-host disk copy: its snapshot couldn't be ended; the sweeper goes on with it");
            }
            return asked.and_then(|_| skip(Skip::InBetween));
        }
        let (sealed, stamp) = self.read_frozen(devices, limits, &of, &key, frozen).await?;
        drop(one_snapshot);
        let name = sealed.id().to_hex();
        if !(self.store).begin_backup_upload(&item, &name, DISK_COPIES_PER_DAY)? {
            // One turned off has none either.
            return skip(match self.is_on(&item)? {
                true => Skip::Allowance,
                false => Skip::Off,
            });
        }
        turn.upload_begun.set(true);
        let sent = self.upload_disk(limits, &item, &sealed).await;
        let Some(file) = sent.context(Stage::Send)? else {
            return skip(Skip::Off);
        };
        drop(sealed);
        let file_id = file.id.to_hex();
        if !self.record_disk(&of, taken_unix, file).await? {
            return skip(Skip::Off);
        }
        let mut stamps = shared.stamps.borrow_mut();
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
        stamps: &RefCell<Stamps>,
    ) -> Result<Option<Outcome>> {
        let now = now_unix();
        let stamped = stamps.borrow().get(&of.item).cloned();
        let Some(stamped) = stamped else {
            return Ok(None);
        };
        // Found bad, or not there: only the disk itself makes another.
        let last = self.store.fit_disk_copy(&of.item, now)?;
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
        if !self.holds(&file).await.context(Stage::Send)? {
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
        of: &Of<'_>,
        turn: &Turn,
    ) -> Result<Result<(u64, Frozen), Skip>> {
        let (pid, mut tries) = (of.pid, 1);
        loop {
            let occupied = devices.occupied().await;
            if let Some(whose) = occupied.context("looking for other snapshots")? {
                turn.in_the_way.replace(Some(whose));
                return Ok(Err(Skip::Occupied));
            }
            check_room(&limits.room, &of.disk, &self.setup.work_dir)?;
            // Before, not after: a copy never says it holds more than it does.
            let taken_unix = now_unix();
            match devices.freeze(pid).await {
                Ok(frozen) => return Ok(Ok((taken_unix, frozen))),
                Err(NotFrozen::NoDisk) => return Ok(Err(Skip::NoDisk)),
                Err(NotFrozen::Stopping) => return Ok(Err(Skip::Stopping)),
                Err(NotFrozen::Refused(why)) => return Ok(Err(Skip::Refused(why))),
                Err(NotFrozen::Briefly(e)) if tries < FREEZE_TRIES => {
                    info!(project = %pid, error = %format!("{e:#}"),
                        "off-host disk copy: a device was held; trying again");
                }
                Err(NotFrozen::Briefly(e) | NotFrozen::InUse(e)) => {
                    return Err(e.context(Stage::Held));
                }
                Err(NotFrozen::Failed(e)) => return Err(e.context(Stage::Freeze)),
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
        let read = read.await.map_err(|e| e.context(Stage::Read));
        // A view that ended under its reader fails the read too, and then the disk is told apart by
        // this. Not asked after any other error: a read that hangs still has the view open.
        let failed_source = |e: &anyhow::Error| {
            let sealing = e.downcast_ref::<jkbase_backup::Error>();
            matches!(sealing, Some(jkbase_backup::Error::Source(_)))
        };
        let read = match read {
            Err(e) if !failed_source(&e) => Err(e),
            read => match (hold.still_exact().await, read) {
                (Ok(()), Ok(read)) => {
                    let well = hold
                        .guest_was_well()
                        .await
                        .context("the copy doesn't count");
                    well.context(Stage::Exact).map(|()| read)
                }
                (Ok(()), Err(e)) => Err(e),
                (Err(not), Ok(_)) => Err(not
                    .context("what was read may not be the disk as it was at one moment")
                    .context(Stage::Exact)),
                (Err(not), Err(e)) => Err(e
                    .context(format!("its view had ended: {not:#}"))
                    .context(Stage::Exact)),
            },
        };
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
                () = sleep_until(hangs) => match wanted.is_reading() {
                    true => bail!("a read of the frozen device hangs"),
                    false => return Err(Ended::Unwritten.into()),
                },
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
    /// then no more. `None` once backups are off, asked all the while: what is sent is locked for a
    /// month, and with no record nobody is billed for it. A file sent in parts is then left unfinished, as
    /// when the server stops. This server's key can't end it: its parts stay until the rule for
    /// unfinished uploads that the bucket must have does, a week after it began
    /// (docs/cold-storage-tier-design.md, "Setting up a backup bucket"). The allowance bounds how many.
    async fn upload_disk(
        &self,
        limits: &DiskLimits,
        item: &ItemId,
        sealed: &SealedFile,
    ) -> Result<Option<FileRef>> {
        let mut sending = std::pin::pin!(async {
            for _ in 0..2 {
                if !self.is_on(item)? {
                    return Ok(None);
                }
                let sent = self.setup.sender.send_sealed(sealed, FileRole::Main).await;
                let file = sent.context("sending the disk")?;
                if self.holds(&file).await? {
                    return Ok(Some(file));
                }
            }
            bail!("the provider doesn't hold the file it just accepted")
        });
        loop {
            tokio::select! {
                sent = &mut sending => return sent,
                () = sleep(limits.ask_every) => {
                    // Can't tell: asked again before the record.
                    if !self.is_on(item).unwrap_or(true) {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// The record, then its row. `false`, and neither, if backups were turned off meanwhile.
    async fn record_disk(&self, of: &Of<'_>, taken_unix: u64, file: FileRef) -> Result<bool> {
        if !self.is_on(&of.item)? {
            return Ok(false);
        }
        let main = catalogue_file(&file);
        let record = CopyRecord::new(of.item, of.kind, taken_unix, vec![file])
            .owned_by(self.store.backup_item_owner(&of.item)?);
        let sent = self.setup.sender.send_record(&record).await;
        let (name, put) = sent.context(Stage::Send)?;
        let sent = SentObject {
            name,
            version_id: put.version_id,
        };
        // Not `Stage::Send`: the copy is off this server, and it is our own store that failed.
        let kept = match of.kind {
            ItemKind::Mail => (self.store).record_mail_disk_copy(&of.item, sent, taken_unix, main),
            _ => (self.store).record_disk_copy(&of.item, sent, taken_unix, main, of.disk.allocated),
        };
        kept.context("keeping the copy in the catalogue")?;
        Ok(true)
    }
}

#[cfg(test)]
#[path = "disk_copy_tests.rs"]
mod tests;

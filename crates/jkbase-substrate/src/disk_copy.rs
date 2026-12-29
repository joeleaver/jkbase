//! The devices for copying an app's data disk while its VM runs (docs/disk-backups-design.md).
//!
//! ```text
//! before   VM ─── loop A ─── image
//! copying  VM ─── live (snapshot-origin) ──┬─ loop B ─── image
//!          copier ─ frozen (snapshot, RO) ─┴─ loop C ─── area
//! after    VM ─── loop B ─── image
//! ```
//!
//! This owns the devices and what must hold about them. When the VM pauses and changes devices is the
//! server's part (`disk_moves.rs`), which also holds the VM's lock for every call that says so.
//! Everything here blocks: not for an async thread. The guest wrote what is on these devices; it is
//! bytes to the host, never read as a filesystem.

mod doubt;
mod leftovers;
mod registry;
mod removal;
mod steps;
mod watch;

use crate::device_io::writes_of;
use crate::dm::{self, Device, Target};
use crate::localloop_disk::validate_id;
use crate::loop_dev::{self, backing};
use crate::loops::{Loops, identity};
use crate::page_cache::pages;
use crate::{Result, SubstrateError};
pub use doubt::Doubt;
pub use leftovers::{Leftover, has_open, has_open_still, loop_open_by};
pub use registry::{AtWork, Copies, TakenOver};
use removal::remove;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
pub use steps::{Back, There};
use watch::Watch;

/// Every device's name starts with this; the host's udev rules know it.
pub const PREFIX: &str = "jkbdisk-";
/// Chunks of 64 KiB, in sectors: fewer seeks than small ones.
const CHUNK: u64 = 128;
const AREA_MAX: u64 = 2 << 30;
/// How long a device's last reader gets to close it.
const CLOSE_WAIT: Duration = Duration::from_secs(10);
/// From a loop leaving the kernel's list to its file's close being seen: up to 28 ms measured, when a
/// dying process had much else to close. No bound, but nobody waits for this one.
const SETTLE: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(2);

fn err<T>(why: impl Into<String>) -> Result<T> {
    Err(SubstrateError::Backend(why.into()))
}

fn also_on<T>(others: &[String]) -> Result<T> {
    err(format!("also on the image: {}", others.join(", ")))
}

/// Where snapshot areas live (one directory per id, outside the data disks) and how devices are named.
#[derive(Debug, Clone)]
pub struct Place {
    pub areas: PathBuf,
    pub prefix: &'static str,
    /// The most bytes one area takes. A disk that is written more than that loses its copy.
    pub area_max: u64,
    /// Whose devices are this place's: several share the kernel's one list of names, and each clears up
    /// its own. Asked with the disk's id, or `None` for a name with our prefix that has no readable
    /// one: exactly one place must own up to that, so that it isn't forgotten.
    pub owns: fn(Option<&str>) -> bool,
}

impl Place {
    pub fn new(areas: impl Into<PathBuf>) -> Self {
        Self {
            areas: areas.into(),
            prefix: PREFIX,
            area_max: AREA_MAX,
            owns: |_| true,
        }
    }

    /// The device the VM runs on during a copy. An id has no colon, so no id makes another's name.
    pub fn live(&self, id: &str) -> String {
        format!("{}live:{id}", self.prefix)
    }

    /// The device the copier reads.
    pub fn frozen(&self, id: &str) -> String {
        format!("{}frozen:{id}", self.prefix)
    }

    /// All devices there are with this place's prefix, whoever made them and for whichever disk.
    pub fn devices(&self) -> Result<Vec<String>> {
        dm::names(self.prefix)
    }

    pub fn area(&self, id: &str) -> PathBuf {
        self.areas.join(id).join("area")
    }

    /// The room that the area of a disk of `disk` bytes takes, all of it from the start: the disk and
    /// 2%, so that a small one can't overflow it, up to the most.
    pub fn area_bytes(&self, disk: u64) -> u64 {
        (disk + disk / 50)
            .min(self.area_max)
            .next_multiple_of(CHUNK * 512)
    }
}

/// Gives up a preparation that nobody holds the lock for: whoever stops or attaches the disk does.
/// One that is ready waits for the lock in here, so that the canceller drops it and waits for nobody.
#[derive(Clone, Default)]
pub struct Cancel(Arc<Preparation>);

#[derive(Default)]
struct Preparation {
    cancelled: AtomicBool,
    parked: Mutex<Option<Prepared>>,
    /// Devices are being made of it: no canceller can stop that any more.
    taken: AtomicBool,
    /// The loop being bound to the image, named before the kernel is asked: that can take a minute.
    binding: Mutex<Option<PathBuf>>,
}

impl Cancel {
    pub fn cancel(&self) {
        drop(self.stop());
    }

    /// As [`cancel`](Self::cancel), leaving the dropping to the caller.
    fn stop(&self) -> Option<Prepared> {
        self.0.cancelled.store(true, Ordering::SeqCst);
        self.parked().take()
    }

    fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }

    fn binding(&self, dev: Option<&Path>) {
        *self.0.binding.lock().unwrap_or_else(|e| e.into_inner()) = dev.map(Path::to_path_buf);
    }

    fn binds(&self, dev: &str) -> bool {
        let binding = self.0.binding.lock().unwrap_or_else(|e| e.into_inner());
        binding.as_deref() == Some(Path::new(dev))
    }

    /// Leave a preparation here while waiting for the VM's lock.
    pub fn park(&self, p: Prepared) -> Result<()> {
        let mut parked = self.parked();
        // Under the same mutex as the canceller's take: one of the two drops it.
        self.check()?;
        *parked = Some(p);
        Ok(())
    }

    /// Take it back, holding the VM's lock.
    pub fn take(&self) -> Result<Prepared> {
        let mut parked = self.parked();
        // Under the mutex, as in `park`: one that is cancelled is the canceller's to drop.
        self.check()?;
        let p = parked
            .take()
            .ok_or_else(|| SubstrateError::Backend("nothing was prepared".into()))?;
        self.0.taken.store(true, Ordering::SeqCst);
        Ok(p)
    }

    fn is_taken(&self) -> bool {
        self.0.taken.load(Ordering::SeqCst)
    }

    fn parked(&self) -> MutexGuard<'_, Option<Prepared>> {
        self.0.parked.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(SubstrateError::CopyGaveWay);
        }
        Ok(())
    }
}

/// A loop bound here and held, so that its number stays its own.
struct Loop {
    dev: PathBuf,
    held: File,
}

impl Loop {
    /// `major:minor`, as a table names it.
    fn number(&self) -> Result<String> {
        let d = self.held.metadata()?.rdev();
        Ok(format!("{}:{}", libc::major(d), libc::minor(d)))
    }

    fn sectors(&self) -> Result<u64> {
        sectors(&self.held)
    }
}

pub(crate) fn sectors(dev: &File) -> Result<u64> {
    const BLKGETSIZE64: u32 = 0x8008_1272;
    let mut bytes = 0u64;
    // SAFETY: the descriptor is open; the kernel writes one u64.
    if unsafe { libc::ioctl(dev.as_raw_fd(), BLKGETSIZE64 as _, &mut bytes) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(bytes / 512)
}

/// The snapshot area: a preallocated file, so that a guest that writes flat out can fill it and
/// nothing else. Deleted when dropped.
struct Area {
    path: PathBuf,
    ino: (u64, u64),
}

impl Area {
    fn make(path: PathBuf, bytes: u64, cancel: &Cancel) -> Result<(Self, File)> {
        let dir = path.parent().expect("an area is in its id's directory");
        std::fs::create_dir_all(dir)?;
        // An area that is there belongs to a device a crash left: that is removed first.
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let m = file.metadata()?;
        let area = Self {
            path,
            ino: (m.dev(), m.ino()),
        };
        const STEP: u64 = 64 << 20;
        let mut at = 0;
        while at < bytes {
            cancel.check()?;
            let n = STEP.min(bytes - at);
            // SAFETY: the descriptor is open.
            match unsafe { libc::posix_fallocate(file.as_raw_fd(), at as _, n as _) } {
                0 => at += n,
                libc::EINTR => {}
                e => return Err(std::io::Error::from_raw_os_error(e).into()),
            }
        }
        Ok((area, file))
    }
}

impl Area {
    /// Leave the file: a device is still on it, and is known by it.
    fn keep(self) {
        std::mem::forget(self);
    }
}

/// What is under a frozen view until that is dropped: its area, and the loop on it if one is.
type Under = (Option<Loop>, Area);

impl Drop for Area {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

/// Everything slow, done while the app runs and nobody holds its lock. Dropped, it leaves nothing.
pub struct Prepared {
    place: Place,
    id: String,
    img: PathBuf,
    /// Device and inode number of the image. A path that leads elsewhere later voids the copy.
    ino: (u64, u64),
    b: Loop,
    c: Loop,
    area: Area,
    watch: Watch,
}

impl Prepared {
    /// Allocate the area and bind loops B and C. The VM's lock isn't needed for a running app. For a
    /// sleeping one the caller holds it, and the disk's lease, as a boot does.
    pub fn new(place: &Place, id: &str, img: &Path, cancel: &Cancel) -> Result<Self> {
        validate_id(id)?;
        cancel.check()?;
        let file = File::options().read(true).write(true).open(img)?;
        let m = file.metadata()?;
        let ino = (m.dev(), m.ino());
        if !m.is_file() || m.len() == 0 || m.len() % 4096 != 0 {
            return err(format!("{} is not a disk image", img.display()));
        }
        let (area, area_file) = Area::make(place.area(id), place.area_bytes(m.len()), cancel)?;
        // Before the first look at who has the image, so that nothing falls between the two.
        let watch = Watch::new(&file)?;
        let bind = |f: &File, name: &Path| -> Result<Loop> {
            cancel.check()?;
            let (dev, held) = loop_dev::bind(f, name, &|dev| cancel.binding(dev))?;
            Ok(Loop { dev, held })
        };
        let c = bind(&area_file, &area.path)?;
        let b = bind(&file, img)?;
        cancel.check()?;
        Ok(Self {
            place: place.clone(),
            id: id.to_string(),
            img: img.to_path_buf(),
            ino,
            b,
            c,
            area,
            watch,
        })
    }

    /// Create both devices, active at once. The caller holds the VM's lock.
    pub fn build(self) -> Result<CopyDevices> {
        let sectors = self.b.sectors()?;
        let (b, c) = (self.b.number()?, self.c.number()?);
        let frozen = (
            self.place.frozen(&self.id),
            Target {
                sectors,
                kind: "snapshot".into(),
                // N: gone with the host, so nothing can bring an old view back.
                params: format!("{b} {c} N {CHUNK}"),
            },
        );
        let live = (
            self.place.live(&self.id),
            Target {
                sectors,
                kind: "snapshot-origin".into(),
                params: b,
            },
        );
        // The snapshot first: the origin learns the chunk size from it when it starts.
        let made = dm::create(&frozen.0, &frozen.1, true)
            .and_then(|_| dm::create(&live.0, &live.1, false))
            .and_then(|d| Ok((d.node()?, d)));
        let (node, device) = match made {
            Ok(d) => d,
            Err(e) => {
                // By the tables, as what is there may be an earlier copy's. What stays is the sweep's.
                self.area.keep();
                drop((self.b, self.c));
                let _ = self.place.clear(&self.id, &self.img, CLOSE_WAIT);
                return Err(e);
            }
        };
        Ok(CopyDevices {
            id: self.id,
            img: self.img,
            ino: self.ino,
            b: self.b,
            loops: Loops::new(),
            live_name: live.0,
            live: device,
            node,
            frozen_name: frozen.0,
            frozen: frozen.1,
            watch: Some(self.watch),
            stray: None,
            removed: AtomicBool::new(false),
            snapshot: Mutex::new(Some((Some(self.c), self.area))),
            view: Mutex::new(View::NotYet),
        })
    }
}

/// What the frozen view is worth. Only [`CopyDevices::committed`] makes it `Exact`.
enum View {
    NotYet,
    Exact,
    Void(String),
}

/// The two devices over one image. While they exist, whoever attaches this disk is given
/// [`node`](Self::node), never a new loop: a write that passes the origin by is missing in the copy.
///
/// Dropped by a copier that gave up or panicked, it takes along what nobody uses. The rest stays as it
/// is, a VM on the live device too, and is the sweep's ([`Place::leftover`]).
pub struct CopyDevices {
    id: String,
    img: PathBuf,
    ino: (u64, u64),
    b: Loop,
    loops: Loops,
    live_name: String,
    live: Device,
    node: PathBuf,
    frozen_name: String,
    frozen: Target,
    /// None for a leftover, whose view is void for good.
    watch: Option<Watch>,
    /// Why a leftover's frozen device isn't ours to touch.
    stray: Option<String>,
    /// The live device is gone. One of its name is a later copy's.
    removed: AtomicBool,
    /// Loop C and its area, while the frozen device exists. Taken before `view`.
    snapshot: Mutex<Option<Under>>,
    /// Never held while anything waits: a VM that is fenced voids it.
    view: Mutex<View>,
}

impl CopyDevices {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The live device, for Firecracker.
    pub fn node(&self) -> &Path {
        &self.node
    }

    /// Loop B, on which the VM ends up and which its records name from just before the move there.
    pub fn loop_dev(&self) -> &Path {
        &self.b.dev
    }

    fn snapshot(&self) -> MutexGuard<'_, Option<Under>> {
        self.snapshot.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn view(&self) -> MutexGuard<'_, View> {
        self.view.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_exact(&self) -> bool {
        matches!(*self.view(), View::Exact)
    }

    fn check_exact(&self) -> Result<()> {
        match &*self.view() {
            View::Exact => Ok(()),
            View::Void(why) => err(format!("void: {why}")),
            View::NotYet => err("there is no frozen view"),
        }
    }

    /// Wait until no VM has the disk: the live device closed, which writes its pages, and no loop but
    /// B left. A Firecracker that was killed may still be dying.
    fn unused(&self) -> Result<()> {
        self.check_live()?;
        self.check_frozen()?;
        let until = Instant::now() + CLOSE_WAIT;
        loop {
            let mut by = self.others()?;
            for dev in &by {
                self.loops.unbind_now(dev, &self.img)?;
            }
            if dm::openers(&self.live_name)? != 0 {
                by.push(self.live_name.clone());
            }
            if by.is_empty() {
                return Ok(());
            }
            if Instant::now() > until {
                return Err(SubstrateError::DiskInUse {
                    scope: self.id.clone(),
                    by: by.join(", "),
                    waited: CLOSE_WAIT,
                });
            }
            std::thread::sleep(POLL);
        }
    }

    /// How often the image was closed by somebody who could write, since the last call.
    fn closed(&self) -> Result<usize> {
        match &self.watch {
            Some(w) => w.closed(),
            None => err("nobody watched the image"),
        }
    }

    /// The loops on the image other than B. An error if B isn't there or the image was replaced.
    fn others(&self) -> Result<Vec<String>> {
        if identity(&self.img)? != self.ino || backing(&self.b.held)? != self.ino {
            return err(format!(
                "{} is no longer the same image",
                self.img.display()
            ));
        }
        let mut bound = self.loops.bound_to(&self.img)?;
        let before = bound.len();
        bound.retain(|d| Path::new(d) != self.b.dev);
        if bound.len() == before {
            return err("the copier's loop is no longer on the image");
        }
        Ok(bound)
    }

    /// THE CONDITION: loop B is the only loop on the image, so that nobody else can write to it.
    fn alone(&self) -> Result<()> {
        let others = self.others()?;
        if others.is_empty() {
            return Ok(());
        }
        also_on(&others)
    }

    /// The live device is the one made here, over loop B.
    fn check_live(&self) -> Result<()> {
        match dm::lookup(&self.live_name)? {
            Some(d) if d == self.live => Ok(()),
            d => err(format!("{} is not as it was made: {d:?}", self.live_name)),
        }
    }

    /// Whether any write came to the live device. The VM alone writes to it, and it had none before the
    /// move, so this is known without asking the guest. Opened only for the look.
    pub fn was_written(&self) -> Result<bool> {
        self.check_live()?;
        // In this order: a page is unwritten until its write is counted.
        let unwritten = pages(&File::open(&self.node)?)?.unwritten;
        Ok(unwritten != 0 || writes_of(self.live.dev)? != 0)
    }

    fn check_frozen(&self) -> Result<Device> {
        match dm::lookup(&self.frozen_name)? {
            Some(d) if d.target == self.frozen => Ok(d),
            d => err(format!("{} is not as it was made: {d:?}", self.frozen_name)),
        }
    }

    /// The moment of the copy for an app that sleeps: nobody has the disk, so there is no pause.
    /// The caller holds the VM's lock and the disk's lease.
    pub fn freeze_asleep(&self) -> Result<()> {
        self.alone()?;
        self.closed()?;
        // Whatever came and went before the line above is on the image, and in the view.
        self.alone()?;
        self.check_live()?;
        self.check_frozen()?;
        self.committed();
        Ok(())
    }

    /// The pause in which the VM came here was unbroken up to its last check.
    pub fn committed(&self) {
        let mut view = self.view();
        if matches!(*view, View::NotYet) {
            *view = View::Exact;
        }
    }

    /// The view is worth nothing from now on, and never will be again.
    pub fn void(&self, why: impl Into<String>) {
        let mut view = self.view();
        if !matches!(*view, View::Void(_)) {
            *view = View::Void(why.into());
        }
    }

    /// The frozen device, to be read with aligned buffers. Refused unless the view is exact so far.
    pub fn open_frozen(&self) -> Result<File> {
        self.check_exact()?;
        let node = self.check_frozen()?.node()?;
        Ok(File::options()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(node)?)
    }

    /// Asked when the reading has ended and before anything read is used: was it the disk as it was at
    /// the one moment? Nobody else can have written since, and the snapshot lost nothing.
    pub fn still_exact(&self) -> Result<()> {
        self.exact_and_alone()?;
        std::thread::sleep(SETTLE);
        self.undisturbed()
    }

    /// The kernel takes a loop off its list a moment before it closes the file, so one that had just
    /// gone at this look is given [`SETTLE`] to show at the next. One that comes from here on is too
    /// late to matter: the reading has ended.
    fn exact_and_alone(&self) -> Result<()> {
        self.or_void(|| {
            self.check_exact()?;
            self.alone()
        })
    }

    fn undisturbed(&self) -> Result<()> {
        self.or_void(|| {
            if self.closed()? != 0 {
                return err("somebody else had the image open for writing");
            }
            self.check_live()?;
            self.check_frozen()?;
            // `used/total metadata`, or a word: Invalid, Overflow.
            match dm::status(&self.frozen_name)? {
                Some(d) if d.target.params.starts_with(|c: char| c.is_ascii_digit()) => {}
                d => return err(format!("the snapshot is lost: {d:?}")),
            }
            // Dropping the view voids it first, so one dropped meanwhile shows here.
            self.check_exact()
        })
    }

    fn or_void(&self, check: impl FnOnce() -> Result<()>) -> Result<()> {
        let checked = check();
        if let Err(e) = &checked {
            self.void(e.to_string());
        }
        checked
    }
}

/// [`CopyDevices::still_exact`] for a copier, which has no share in the devices while it waits: a boot
/// that ends the copy meanwhile would find loop B kept.
pub fn still_exact(copy: &Weak<CopyDevices>) -> Result<()> {
    let there = || {
        let gone = || SubstrateError::Backend("the copy gave way".into());
        copy.upgrade().ok_or_else(gone)
    };
    there()?.exact_and_alone()?;
    std::thread::sleep(SETTLE);
    there()?.undisturbed()
}

#[cfg(test)]
mod tests;

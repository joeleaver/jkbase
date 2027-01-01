//! Putting a VM to sleep so that it can change its mind.
//!
//! Firecracker writes a snapshot on the thread that also answers its API: until the whole of guest
//! memory is written and flushed, the VM is paused and nothing can resume it. On a disk that other
//! work keeps busy that takes minutes. So Firecracker writes into host RAM ([`Staged`]), which takes
//! seconds (plus its flush of the guest's drives, short for an idle guest), and the slow way to the
//! disk is ours: at every moment of it the VM can be resumed, its memory being where it always was.
//!
//! A snapshot and its VM must never both go on. Nothing here makes a snapshot usable; the caller
//! does, after [`VmInstance::end_paused`] confirmed the VM's death, or resumes the VM and drops it.

use super::jailed::{BESIDES_GUEST, Jail, Raised};
use super::{FcHandle, VmInstance, proc_alive_at, proc_starttime};
use crate::firecracker::Refused;
use anyhow::{Context, Result, bail, ensure};
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::{Instant, timeout};
use tracing::{info, warn};

/// How long a pause or a resume may go unanswered, or a snapshot show no progress, before
/// Firecracker counts as hung. It is generous because the thread that answers also does the guest's
/// disk I/O, and flushes its drives before a snapshot, also one that goes to RAM: all that waits for
/// everybody else's writes. Giving up means killing the VM, so a caller for whom somebody waits
/// gives up sooner.
const QUIET: Duration = Duration::from_secs(600);
/// How long a snapshot into RAM may take in all, whatever its files do: they are the VMM's, which could
/// make them look busy for ever and keep the [`Room`] from others. The flush of the drives may be as slow
/// as [`QUIET`] allows; what follows only fills RAM, from RAM. Longer would help no VM: it stands still
/// meanwhile, an idle one's memory was read in and its drives flushed before the pause, and whoever waits
/// for one gives up far sooner. What ends here costs its VM one cold boot.
const INTO_RAM: Duration = QUIET.saturating_add(Duration::from_secs(300));
/// Host RAM that snapshots leave alone.
const RAM_KEPT: u64 = 2 << 30;
/// Memory is skipped or written in pieces of this size.
const PIECE: usize = 64 << 10;
/// Written out before going on, so that no flush is long and a stop never waits for much.
const FLUSH_EVERY: u64 = 32 << 20;

/// Firecracker didn't answer in time: the VM can be neither resumed nor left, only killed.
#[derive(Debug)]
pub struct Hung(pub String);

impl std::fmt::Display for Hung {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Hung {}

/// A write of the guest's that didn't get to the disk, as [`MemoryReader::flush_drives`] learned. The
/// kernel tells that only once to whoever opens the device later; the guest hears of it through
/// Firecracker's own descriptor, as long as that one stays open.
#[derive(Debug)]
pub struct WriteFailed(pub std::io::Error);

impl std::fmt::Display for WriteFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a write of the guest's failed: {}", self.0)
    }
}

impl std::error::Error for WriteFailed {}

/// RAM promised to snapshots in progress.
static PROMISED: AtomicU64 = AtomicU64::new(0);

/// Room in host RAM for one snapshot, given back on drop.
#[derive(Debug)]
pub struct Room(u64);

impl Room {
    /// For a guest of `mem_mib` and what a snapshot has besides; `None` if the host is too short of
    /// memory.
    pub fn reserve(mem_mib: u32) -> Option<Self> {
        let info = std::fs::read_to_string("/proc/meminfo").ok()?;
        Self::within(Self::needed(mem_mib), available(&info)?, &PROMISED)
    }

    /// As much as a jail's limits are raised by.
    fn needed(mem_mib: u32) -> u64 {
        (u64::from(mem_mib) << 20) + BESIDES_GUEST
    }

    /// Without asking how much there is, for tests of what follows.
    #[doc(hidden)]
    pub fn unchecked() -> Self {
        Room(0)
    }

    fn within(bytes: u64, available: u64, promised: &AtomicU64) -> Option<Self> {
        // What is promised may be in use already and then counts twice: on the safe side.
        let before = promised.fetch_add(bytes, Ordering::SeqCst);
        if available < before + bytes + RAM_KEPT {
            promised.fetch_sub(bytes, Ordering::SeqCst);
            return None;
        }
        Some(Room(bytes))
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        PROMISED.fetch_sub(self.0, Ordering::SeqCst);
    }
}

fn available(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib << 10)
}

/// The files of a snapshot in `dir`: the VM's state and its memory.
pub fn files_in(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join("snapshot"), dir.join("mem"))
}

/// A snapshot that Firecracker itself wrote into this directory. It can change the files for as long as
/// it lives, so [`VmInstance::end_paused`] looks at them only after its death.
#[derive(Debug)]
#[must_use = "nobody has looked at it yet"]
pub struct ByFirecracker(PathBuf);

impl ByFirecracker {
    /// The same as a copy from RAM is held to ([`Staged::copy_to`]).
    fn check(&self, mem_mib: u32) -> Result<()> {
        let (state, mem) = files_in(&self.0);
        let len = |file: &Path| -> Result<u64> {
            let m = std::fs::symlink_metadata(file)
                .with_context(|| format!("look at {}", file.display()))?;
            ensure!(m.is_file(), "{} is no file", file.display());
            Ok(m.len())
        };
        Sizes::of_guest(u64::from(mem_mib) << 20).check(len(&state)?, len(&mem)?)
    }
}

/// A whole snapshot in host RAM, gone with this value. If our process ends first: a jailed VM's at the
/// VM's next adoption or end, any other's at once.
#[derive(Debug)]
pub struct Staged {
    state: File,
    mem: File,
    /// How long each has to be, where the host knows. A jailed VMM can still change its files, so nothing
    /// it says about them is taken beyond this, and what is read may be worthless.
    sizes: Option<Sizes>,
    held: Held,
}

/// Of a whole snapshot.
#[derive(Debug, Clone, Copy)]
pub(super) struct Sizes {
    /// The guest's memory, to the byte.
    pub(super) mem: u64,
    pub(super) most_state: u64,
}

impl Sizes {
    pub(super) fn of_guest(mem: u64) -> Self {
        Sizes {
            mem,
            most_state: BESIDES_GUEST,
        }
    }

    fn check(&self, state: u64, mem: u64) -> Result<()> {
        ensure!(
            mem == self.mem && state > 0 && state <= self.most_state,
            "the snapshot isn't the VM's: {mem} bytes of memory and {state} of state"
        );
        Ok(())
    }
}

/// What a snapshot in RAM keeps until it is gone.
#[derive(Debug)]
enum Held {
    Room { _room: Room },
    Jail(Raised),
}

fn ram_file(name: &std::ffi::CStr) -> Result<File> {
    // SAFETY: a valid C string, and the descriptor is ours alone.
    unsafe {
        let fd = libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error()).context("memfd_create");
        }
        Ok(File::from_raw_fd(fd))
    }
}

/// The name under which Firecracker, another process, can open a file of ours.
fn seen_from_outside(f: &File) -> String {
    format!("/proc/{}/fd/{}", std::process::id(), f.as_raw_fd())
}

impl Staged {
    fn empty(room: Room) -> Result<Self> {
        Ok(Staged {
            state: ram_file(c"vm-state")?,
            mem: ram_file(c"vm-memory")?,
            sizes: None,
            held: Held::Room { _room: room },
        })
    }

    fn in_jail(raised: Raised) -> Result<Self> {
        let (state, mem, sizes) = raised.to_read()?;
        Ok(Staged {
            state,
            mem,
            sizes: Some(sizes),
            held: Held::Jail(raised),
        })
    }

    /// Write it into `dir` and flush it. Memory that is all zeros becomes a hole, which reads the
    /// same: most of a small app's memory was never used. An error, also after `stop`, leaves
    /// files that aren't a snapshot. Blocks.
    pub fn copy_to(self, dir: &Path, stop: &AtomicBool) -> Result<()> {
        let copied = self.write_into(dir, stop);
        // This thread is one that may wait for that.
        if let Held::Jail(raised) = self.held {
            raised.end();
        }
        copied
    }

    fn write_into(&self, dir: &Path, stop: &AtomicBool) -> Result<()> {
        // Asked once: the files may grow while they are read.
        let (state, mem) = (self.state.metadata()?.len(), self.mem.metadata()?.len());
        // Emptied, or cut short, it would be the VM's end: the caller kills it for this one.
        ensure!(state > 0 && mem > 0, "the snapshot is empty");
        if let Some(whole) = self.sizes {
            whole.check(state, mem)?;
        }
        let (state_path, mem_path) = files_in(dir);
        for (from, len, to) in [
            (&self.state, state, &state_path),
            (&self.mem, mem, &mem_path),
        ] {
            copy_sparse(from, len, to, stop).with_context(|| format!("write {}", to.display()))?;
        }
        File::open(dir)?.sync_all()?;
        Ok(())
    }
}

/// The first `len` bytes of `from`. An error if it is shorter by now.
fn copy_sparse(from: &File, len: u64, to: &Path, stop: &AtomicBool) -> Result<()> {
    let out = File::create_new(to)?;
    out.set_len(len)?;
    let mut buf = vec![0u8; PIECE];
    let (mut at, mut unflushed) = (0, 0);
    while at < len {
        if stop.load(Ordering::Relaxed) {
            bail!("stopped");
        }
        let n = PIECE.min((len - at) as usize);
        let piece = &mut buf[..n];
        from.read_exact_at(piece, at)?;
        if piece.iter().any(|b| *b != 0) {
            out.write_all_at(piece, at)?;
            unflushed += n as u64;
            if unflushed >= FLUSH_EVERY {
                out.sync_data()?;
                unflushed = 0;
            }
        }
        at += n as u64;
    }
    out.sync_all()?;
    Ok(())
}

/// Reads a running VM's memory, for what it does to the host: afterwards all of it is in RAM, also
/// what was swapped out, or never read since it was restored from a file. Without this Firecracker
/// would wait for the disk while the guest is paused.
#[derive(Debug, Clone, Copy)]
pub struct MemoryReader {
    pid: u32,
    starttime: u64,
}

impl MemoryReader {
    /// Smaller mappings are Firecracker's own.
    const GUEST_MAPPING: u64 = 64 << 20;

    /// Blocks. What it reads is the guest's: it goes nowhere.
    pub fn read_in(&self, stop: &AtomicBool) -> Result<()> {
        let mem = File::open(format!("/proc/{}/mem", self.pid))?;
        let maps = std::fs::read_to_string(format!("/proc/{}/maps", self.pid))?;
        if !proc_alive_at(self.pid, self.starttime) {
            bail!("the VM is gone");
        }
        let mut buf = vec![0u8; 1 << 20];
        for (start, end) in large_mappings(&maps, Self::GUEST_MAPPING) {
            let mut at = start;
            while at < end {
                if stop.load(Ordering::Relaxed) {
                    bail!("stopped");
                }
                let n = buf.len().min((end - at) as usize);
                match mem.read_at(&mut buf[..n], at)? {
                    0 => bail!("the VM is gone"),
                    n => at += n as u64,
                }
            }
        }
        Ok(())
    }

    /// Writes out what the guest left in the host's cache of its loop-backed drives, also of one under
    /// a disk copy's live device, which would otherwise be done with the guest paused. Blocks. The
    /// device is let go within one step of `stop` or the VM's death, as whoever attaches the disk next
    /// waits for that. One drive's error doesn't keep the others from it. [`WriteFailed`] is told
    /// before any other.
    pub fn flush_drives(&self, stop: &dyn Fn() -> bool) -> Result<()> {
        let mut failed: Option<anyhow::Error> = None;
        let lost = |e: &anyhow::Error| e.is::<WriteFailed>();
        let sys = Path::new("/sys");
        for fd in std::fs::read_dir(format!("/proc/{}/fd", self.pid))? {
            // By the device, not by its name: in a jail that is another.
            let Ok(open) = std::fs::metadata(fd?.path()) else {
                continue;
            };
            let name = drive_name(sys, open.file_type().is_block_device(), open.rdev());
            let Some(name) = name else {
                continue;
            };
            let dev = Path::new("/dev").join(&name);
            if let Err(e) = self.flush_drive(&dev, &name, stop) {
                if stop() || !proc_alive_at(self.pid, self.starttime) {
                    return Err(failed.filter(lost).unwrap_or(e));
                }
                if failed.is_none() || (lost(&e) && !failed.as_ref().is_some_and(lost)) {
                    failed = Some(e.context(format!("flush {}", dev.display())));
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    fn flush_drive(&self, dev: &Path, name: &str, stop: &dyn Fn() -> bool) -> Result<()> {
        const STEP: u64 = 8 << 20;
        let file = file_under(Path::new("/sys/block"), name)?;
        {
            let mut dev = File::open(dev)?;
            let len = dev.seek(SeekFrom::End(0))?;
            for at in (0..len).step_by(STEP as usize) {
                if stop() {
                    bail!("stopped");
                }
                if !proc_alive_at(self.pid, self.starttime) {
                    bail!("the VM is gone");
                }
                write_out(&dev, at, STEP).map_err(WriteFailed)?;
            }
        }
        // The loop device wrote into its file's cache. Holding that file is in nobody's way.
        File::open(file)?.sync_all().map_err(WriteFailed)?;
        Ok(())
    }
}

/// The block device a file is, if it is a loop or a device-mapper one. `sys` is `/sys`.
fn drive_name(sys: &Path, block_device: bool, rdev: u64) -> Option<String> {
    if let Some(n) = loop_number(block_device, rdev) {
        return Some(format!("loop{n}"));
    }
    // Their major number is given out anew at each start of the host.
    let of = format!("dev/block/{}:{}", libc::major(rdev), libc::minor(rdev));
    let at = std::fs::read_link(sys.join(of))
        .ok()
        .filter(|_| block_device)?;
    let name = at.file_name()?.to_str()?;
    name.starts_with("dm-").then(|| name.to_string())
}

/// Which loop device a file is, if it is one.
fn loop_number(block_device: bool, rdev: u64) -> Option<u32> {
    const LOOP_MAJOR: u32 = 7;
    (block_device && libc::major(rdev) == LOOP_MAJOR).then(|| libc::minor(rdev))
}

/// The file of the block device `name`: a loop, or a copy's live device, which has one loop under it.
/// `sys` is `/sys/block`.
fn file_under(sys: &Path, name: &str) -> Result<PathBuf> {
    let mut dev = sys.join(name);
    if name.starts_with("dm-") {
        let mut under = std::fs::read_dir(dev.join("slaves"))?;
        dev = under.next().context("nothing is under it")??.path();
    }
    let file = std::fs::read_to_string(dev.join("loop/backing_file"))?;
    Ok(file.trim_end_matches('\n').into())
}

/// Write out the dirty pages in a part of `f`, and wait for them.
fn write_out(f: &File, at: u64, len: u64) -> std::io::Result<()> {
    let how = libc::SYNC_FILE_RANGE_WAIT_BEFORE
        | libc::SYNC_FILE_RANGE_WRITE
        | libc::SYNC_FILE_RANGE_WAIT_AFTER;
    // SAFETY: plain numbers, on a descriptor that `f` keeps open.
    let r = unsafe { libc::sync_file_range(f.as_raw_fd(), at as i64, len as i64, how) };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The writable mappings of at least `least` bytes in a `/proc/<pid>/maps`.
fn large_mappings(maps: &str, least: u64) -> Vec<(u64, u64)> {
    maps.lines()
        .filter_map(|l| {
            let mut fields = l.split(' ');
            let (start, end) = fields.next()?.split_once('-')?;
            let writable = fields.next()?.starts_with("rw");
            let start = u64::from_str_radix(start, 16).ok()?;
            let end = u64::from_str_radix(end, 16).ok()?;
            (writable && end - start >= least).then_some((start, end))
        })
        .collect()
}

impl VmInstance {
    /// `None` once the process has exited.
    pub fn memory_reader(&self) -> Option<MemoryReader> {
        let (pid, starttime) = match &self.handle {
            FcHandle::Owned(p) => (p.id()?, proc_starttime(p.id()?)?),
            FcHandle::Adopted {
                fc_pid,
                fc_starttime,
            } => (*fc_pid, *fc_starttime),
        };
        Some(MemoryReader { pid, starttime })
    }

    /// Whether it runs in a jail, where it opens no file but those its jail holds ready.
    pub fn is_jailed(&self) -> bool {
        self.jail.is_some()
    }

    /// Whether [`snapshot_into_ram`](Self::snapshot_into_ram) can be asked for now, given [`Room`]. Not
    /// if its jail has no RAM for that, nor while the VM's last snapshot is still in it, as one that was
    /// called off is for a moment: [`snapshot_into_dir`](Self::snapshot_into_dir) always can.
    pub fn takes_ram_snapshot(&self) -> bool {
        self.jail.as_ref().is_none_or(|j| j.ram_is_free())
    }

    /// The guest's memory as it was started with, where its jail can tell: what a role has may be another
    /// by now than when a VM was started that this process adopted.
    pub fn mem_mib(&self) -> Option<u32> {
        let bytes = self.jail.as_ref()?.guest_mem()?;
        u32::try_from(bytes >> 20).ok()
    }

    /// Whether the VM can no longer be snapshotted, only run on or be stopped.
    ///
    /// Firecracker sends each vCPU a message for a pause, a save or a resume and reads one answer
    /// from each. A vCPU that misses its 30 s leaves an answer behind, as does every vCPU after it,
    /// and from then on each request reads the answer to an earlier one. Nothing reads more answers
    /// than it causes, so the surplus stays for the life of the process. Trying until the answers
    /// happen to fit isn't safe: what a save then reads may be the registers from an earlier one, a
    /// snapshot that looks whole and isn't.
    ///
    /// A process that adopts the VM starts without this knowledge and learns it the same way: a vCPU
    /// answers the next pause with what it said to an earlier request, or if that happens to be a
    /// pause too, the save after it, which then fails.
    pub fn out_of_step(&self) -> bool {
        self.out_of_step.load(Ordering::Relaxed)
    }

    /// The answer to a pause or resume; noted if it shows the vCPUs [`out_of_step`](Self::out_of_step).
    async fn vcpus(&self, asked: impl Future<Output = Result<()>>, what: &str) -> Result<()> {
        let answer = timeout(QUIET, asked)
            .await
            .map_err(|_| Hung(format!("no answer to the {what}")))?;
        if let Err(e) = &answer
            && e.is::<Refused>()
        {
            self.out_of_step.store(true, Ordering::Relaxed);
        }
        // It answers one request after the other.
        if let Some(jail) = &self.jail
            && answer.as_ref().err().is_none_or(|e| e.is::<Refused>())
        {
            jail.snapshot_is_over();
        }
        answer
    }

    /// Pause the VM. After an error some of its CPUs may stand still, or do so a moment later:
    /// [`resume`](Self::resume) or stop it. Until Firecracker gets to it, the guest runs.
    pub async fn pause(&self) -> Result<()> {
        info!(self.id, "pausing VM for snapshot");
        self.vcpus(self.client.pause_vm(), "pause").await
    }

    /// Put the paused VM's data drive on `dev`, which a snapshot taken from here on names. An answered
    /// error leaves it where it was; without an answer it may be on either.
    pub async fn move_data_drive(&self, dev: &Path) -> Result<()> {
        let seen = self.data_drive().seen_as(dev)?;
        info!(self.id, dev = %dev.display(), "moving the data drive");
        let seen = seen.to_string_lossy();
        timeout(QUIET, self.client.patch_drive("data", &seen))
            .await
            .map_err(|_| Hung("no answer to the drive's move".into()))?
    }

    /// Snapshot the paused VM into RAM. For a jailed VM only if it
    /// [`takes_ram_snapshot`](Self::takes_ram_snapshot): it writes into its jail's own files, and has
    /// that much more memory until the [`Staged`] is gone. The VM can go on at any moment of that.
    pub async fn snapshot_into_ram(&self, room: Room) -> Result<Staged> {
        if let Some(jail) = &self.jail {
            let ours = jail.raise(room).await?;
            let (state, mem) = Jail::SNAPSHOT_IN_RAM;
            return match self
                .snapshot(state, mem, || ours.written(), Some(INTO_RAM))
                .await
            {
                // It may still be writing.
                Err(e) if !e.is::<Refused>() => Err(e),
                answered => {
                    let raised = ours.done();
                    answered?;
                    Staged::in_jail(raised)
                }
            };
        }
        let staged = Staged::empty(room)?;
        let (state, mem) = (
            seen_from_outside(&staged.state),
            seen_from_outside(&staged.mem),
        );
        let written = || staged.mem.metadata().map_or(0, |m| m.blocks());
        self.snapshot(&state, &mem, written, Some(INTO_RAM)).await?;
        Ok(staged)
    }

    /// The same straight into `dir`, for a host without the RAM. Until it is done the VM can't be
    /// resumed.
    pub async fn snapshot_into_dir(&self, dir: &Path) -> Result<ByFirecracker> {
        if let Some(jail) = &self.jail {
            let (state, mem) = Jail::SNAPSHOT;
            let written = || blocks_of(jail.memory_file());
            self.snapshot(state, mem, written, None).await?;
            jail.keep_snapshot(dir)?;
            return Ok(ByFirecracker(dir.into()));
        }
        let (state, mem) = files_in(dir);
        let written = || blocks_of(&mem);
        self.snapshot(
            &state.to_string_lossy(),
            &mem.to_string_lossy(),
            written,
            None,
        )
        .await?;
        Ok(ByFirecracker(dir.into()))
    }

    /// `state` and `mem` as Firecracker sees them, `written` how much there is of the memory,
    /// `most` how long it may take even so.
    async fn snapshot(
        &self,
        state: &str,
        mem: &str,
        written: impl Fn() -> u64,
        most: Option<Duration>,
    ) -> Result<()> {
        info!(self.id, "creating snapshot");
        let work = self.client.create_snapshot(state, mem);
        while_it_moves(work, written, QUIET, most).await
    }

    /// Let the VM go on where it stopped, also after a pause that failed. An error means that it
    /// may stand still for good.
    pub async fn resume(&self) -> Result<()> {
        match self.vcpus(self.client.resume_vm(), "resume").await {
            // Firecracker tells every vCPU to run before it reads the first answer, and each does
            // as it was told last. So the VM runs; only the answers don't fit.
            Err(e) if e.is::<Refused>() => {
                warn!(self.id, error = format!("{e:#}"), "VM resumed out of step");
                Ok(())
            }
            done => done,
        }
    }

    /// Kill the paused VM, whose snapshot is complete. `Ok` only once it is dead and the snapshot, if
    /// Firecracker wrote it to the disk itself, is as long as one of a guest with `mem_mib`: it must
    /// not be used before, and never after an error.
    pub async fn end_paused(&mut self, wrote: Option<ByFirecracker>, mem_mib: u32) -> Result<()> {
        info!(self.id, "snapshot created, killing process");
        self.kill().await?;
        wrote.map_or(Ok(()), |snapshot| snapshot.check(mem_mib))
    }

    /// Snapshot the VM, which has `mem_mib`, into `snapshot_dir` and end it, in one go. Returns the
    /// snapshot's files.
    pub async fn hibernate(
        &mut self,
        snapshot_dir: &Path,
        mem_mib: u32,
    ) -> Result<(PathBuf, PathBuf)> {
        tokio::fs::create_dir_all(snapshot_dir).await?;
        self.pause().await?;
        let wrote = self.snapshot_into_dir(snapshot_dir).await?;
        self.end_paused(Some(wrote), mem_mib).await?;
        Ok(files_in(snapshot_dir))
    }
}

fn blocks_of(file: &Path) -> u64 {
    std::fs::metadata(file).map_or(0, |m| m.blocks())
}

/// `work`, given up once `written` has stood still for `quiet`, or after `most`.
async fn while_it_moves(
    work: impl Future<Output = Result<()>>,
    written: impl Fn() -> u64,
    quiet: Duration,
    most: Option<Duration>,
) -> Result<()> {
    tokio::pin!(work);
    let began = Instant::now();
    let (mut seen, mut since) = (written(), Instant::now());
    loop {
        if let Ok(done) = timeout(Duration::from_secs(1), &mut work).await {
            return done;
        }
        if let Some(most) = most.filter(|m| began.elapsed() >= *m) {
            return Err(Hung(format!("the snapshot isn't done after {most:?}")).into());
        }
        let now = written();
        if now != seen {
            (seen, since) = (now, Instant::now());
        } else if since.elapsed() >= quiet {
            return Err(Hung(format!("the snapshot made no progress for {quiet:?}")).into());
        }
    }
}

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod tests;

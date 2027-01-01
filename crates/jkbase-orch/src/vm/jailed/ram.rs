//! A jailed VM's snapshot in host RAM: two files on a tmpfs of the VM's own, mounted in its chroot
//! before the jailer is spawned, so the VMM can write them by a path it sees. Empty they cost nothing.
//!
//! - **P0-JAIL-RAM-1** The VMM may write, cut or grow them at any time, also while we read. It can
//!   create nothing beside them (the directory is root's), its cgroup is charged for every page, and the
//!   tmpfs has a size. A reader takes the length once, and no other than a whole snapshot's.
//! - **P0-JAIL-RAM-2** Its limits are raised by that size for one snapshot. They come down only when the
//!   files are empty: lowered over a full one, the kernel would kill the VM. Until both is done the
//!   host's memory counts as promised ([`Room`]).

use super::clear::Dir;
use crate::vm::snapshot::{Room, Sizes};
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::{error, warn};

/// By their paths in the chroot: the VM's state and its memory.
pub(super) const INSIDE: (&str, &str) = ("snap/ram/state", "snap/ram/mem");
const STATE: &str = "state";
const MEM: &str = "mem";
/// What a snapshot may take beyond the guest's memory. Never change it while VMs may run that
/// were started with another: by it a reader tells how large the guest is.
pub(in crate::vm) const BESIDES_GUEST: u64 = 64 << 20;
/// The directory and the two files, with a little to spare.
const INODES: u32 = 8;

/// The two files, opened by us, so that no path in the chroot is followed again.
#[derive(Debug)]
pub(super) struct RamFiles {
    pub(super) state: File,
    pub(super) mem: File,
    /// Of the tmpfs, as the kernel says.
    pub(super) size: u64,
    /// Of a snapshot whose end failed: until a later one's doesn't, or the VM is gone.
    pub(super) kept: Option<Room>,
}

/// The files of one VM, and what is known of them also while a snapshot has them.
#[derive(Debug)]
pub(super) struct Ram {
    /// Whoever holds it is the only one who writes or reads a snapshot there.
    pub(super) files: Arc<Mutex<RamFiles>>,
    /// The guest's memory in bytes, as [`RamFiles::guest`] has it.
    pub(super) guest: Option<u64>,
}

impl Ram {
    pub(super) fn new(files: RamFiles) -> Self {
        Self {
            guest: files.guest(),
            files: Arc::new(Mutex::new(files)),
        }
    }
}

impl RamFiles {
    /// Mount the tmpfs in a fresh chroot, for a guest of `mem_mib`, and make the files in it.
    pub(super) fn make(root: &Path, uid: u32, mem_mib: u32) -> Result<Self> {
        let at = root.join("snap/ram");
        std::fs::create_dir(&at).with_context(|| format!("create {}", at.display()))?;
        mount_tmpfs(&at, (u64::from(mem_mib) << 20) + BESIDES_GUEST)?;
        for name in [STATE, MEM] {
            let file = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(at.join(name))
                .with_context(|| format!("create {name} in RAM"))?;
            fchown(&file, Some(0), Some(uid))?;
            file.set_permissions(PermissionsExt::from_mode(0o660))?;
        }
        Self::find(root)?.context("the jail's tmpfs isn't there")
    }

    /// Those of the chroot at `root`. `None` if nothing is mounted there, or it was never finished.
    pub(super) fn find(root: &Path) -> Result<Option<Self>> {
        let Some(root) = Dir::open(root)? else {
            return Ok(None);
        };
        let Some(dir) = root.below("snap")?.map(|d| d.below("ram")).transpose()? else {
            return Ok(None);
        };
        let Some(dir) = dir else { return Ok(None) };
        if dir.fd.metadata()?.dev() == root.fd.metadata()?.dev() {
            return Ok(None);
        }
        let Some(size) = tmpfs_size(&dir.fd)? else {
            return Ok(None);
        };
        let open = |name| match File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.path(name))
        {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            file => file
                .map(Some)
                .with_context(|| format!("open {name} in RAM")),
        };
        let (Some(state), Some(mem)) = (open(STATE)?, open(MEM)?) else {
            return Ok(None);
        };
        Ok(Some(Self {
            state,
            mem,
            size,
            kept: None,
        }))
    }

    /// The guest's memory: the tmpfs was made larger than that by [`BESIDES_GUEST`]. `None` if it wasn't.
    fn guest(&self) -> Option<u64> {
        self.size.checked_sub(BESIDES_GUEST)
    }

    /// Give the RAM back. Blocks for as long as the kernel needs to free it.
    pub(super) fn truncate(&self) -> Result<()> {
        let (state, mem) = (self.state.set_len(0), self.mem.set_len(0));
        state.and(mem).context("empty a snapshot in RAM")
    }
}

fn mount_tmpfs(at: &Path, size: u64) -> Result<()> {
    let to = std::ffi::CString::new(at.as_os_str().as_encoded_bytes())?;
    let options = format!("size={size},nr_inodes={INODES},mode=0711");
    let options = std::ffi::CString::new(options)?;
    let flags = libc::MS_NODEV | libc::MS_NOSUID | libc::MS_NOEXEC;
    let tmpfs = c"tmpfs".as_ptr();
    // SAFETY: NUL-terminated strings that outlive the call.
    let rc = unsafe { libc::mount(tmpfs, to.as_ptr(), tmpfs, flags, options.as_ptr().cast()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("mount a tmpfs at {}", at.display()));
    }
    Ok(())
}

/// The size of the tmpfs `dir` is on, if it is on one.
fn tmpfs_size(dir: &File) -> Result<Option<u64>> {
    // SAFETY: all zeros is a valid value of this plain struct.
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: an open descriptor, and room for the answer.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), &mut fs) } != 0 {
        return Err(std::io::Error::last_os_error()).context("which filesystem is in the jail");
    }
    let is = fs.f_type == libc::TMPFS_MAGIC;
    Ok(is.then_some(fs.f_blocks * fs.f_bsize as u64))
}

/// The files, ours alone, and the VM's limits raised by their size. Its end, however it comes, is
/// P0-JAIL-RAM-2: on a thread of its own, as freeing gigabytes takes a while.
#[derive(Debug)]
pub(in crate::vm) struct Raised(Option<Held>);

#[derive(Debug)]
struct Held {
    /// The cgroup's files, opened: when the VM is dead, the next one's of the same name isn't touched.
    limits: [(File, u64); 2],
    /// `None` only once it is given back or kept.
    room: Option<Room>,
    /// Last, so whoever gets them next finds them empty and the limits as they were.
    files: OwnedMutexGuard<RamFiles>,
}

impl Raised {
    /// `limits` are the names of those that count RAM, in the cgroup `leaf`, with what they are
    /// otherwise. Blocks.
    pub(super) fn new(
        files: OwnedMutexGuard<RamFiles>,
        leaf: &Path,
        limits: [(&str, u64); 2],
        room: Room,
    ) -> Result<Self> {
        // The VMM may have put something there since.
        files.truncate()?;
        let size = files.size;
        let open = |(name, normal)| {
            let file = File::options().write(true).open(leaf.join(name));
            let file = file.with_context(|| format!("open the jail's {name}"))?;
            anyhow::Ok((file, normal))
        };
        let [ram, swap] = limits;
        let mut held = Held {
            limits: [open(ram)?, open(swap)?],
            room: Some(room),
            files,
        };
        for (file, normal) in &mut held.limits {
            let raised = normal.checked_add(size).context("a limit out of range")?;
            set(file, raised).context("raise the jail's limits for a snapshot")?;
        }
        Ok(Self(Some(held)))
    }

    fn files(&self) -> &RamFiles {
        &self.0.as_ref().expect("it is taken only at the end").files
    }

    /// What is there of the memory by now, in blocks.
    pub(super) fn written(&self) -> u64 {
        self.files().mem.metadata().map_or(0, |m| m.blocks())
    }

    /// Descriptors of the state and the memory, and how long those have to be.
    pub(in crate::vm) fn to_read(&self) -> Result<(File, File, Sizes)> {
        let files = self.files();
        let guest = files.guest().context("the jail's tmpfs is too small")?;
        let sizes = Sizes::of_guest(guest);
        Ok((files.state.try_clone()?, files.mem.try_clone()?, sizes))
    }

    /// The end, here and now. Blocks.
    pub(in crate::vm) fn end(mut self) {
        drop(self.0.take());
    }
}

impl Drop for Raised {
    fn drop(&mut self) {
        let Some(held) = self.0.take() else { return };
        let end = std::thread::Builder::new().name("vm-ram".into());
        if let Err(e) = end.spawn(move || drop(held)) {
            // The closure was dropped, and `held` with it: it is done all the same.
            warn!(error = %e, "no thread to give a snapshot's RAM back");
        }
    }
}

impl Held {
    /// Whether nothing is left of the snapshot.
    fn give_back(&mut self) -> bool {
        if let Err(e) = self.files.truncate() {
            error!(error = %format!("{e:#}"), "a jail's limits stay raised");
            return false;
        }
        let mut lowered = true;
        for (file, normal) in &mut self.limits {
            match set(file, *normal) {
                // The cgroup went with the VM.
                Err(e) if e.raw_os_error() == Some(libc::ENODEV) => {}
                Err(e) => {
                    error!(error = %e, "a jail's limit stays raised");
                    lowered = false;
                }
                Ok(()) => {}
            }
        }
        lowered
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let done = self.give_back();
        let room = self.room.take();
        self.files.kept = room.filter(|_| !done);
    }
}

/// One write is one value for a cgroup.
fn set(limit: &mut File, value: u64) -> std::io::Result<()> {
    limit.write_all(format!("{value}\n").as_bytes())
}

/// Empty `files` without waiting for it.
pub(super) fn empty_aside(files: RamFiles) {
    let aside = std::thread::Builder::new().name("vm-ram".into());
    // Without a thread they are closed here, and go with their tmpfs.
    if let Err(e) = aside.spawn(move || files.truncate()) {
        warn!(error = %e, "no thread to give a snapshot's RAM back");
    }
}

/// What a snapshot that wasn't finished left, before the limits count again. Blocks.
pub(super) fn empty_leftovers(files: Option<&RamFiles>) -> Result<()> {
    let Some(files) = files else { return Ok(()) };
    files.truncate()?;
    let left = files.mem.metadata()?.blocks() + files.state.metadata()?.blocks();
    ensure!(left == 0, "a snapshot in RAM is being written");
    Ok(())
}

#[cfg(test)]
#[path = "ram_tests.rs"]
pub(super) mod tests;

//! One loop device, held open. An open descriptor keeps a loop bound to its file, by the kernel's
//! rules (`drivers/block/loop.c`, v6.8 and v7.0):
//!
//! - A bound loop becomes free only in `__loop_clr_fd`. While somebody else has it open,
//!   `LOOP_CLR_FD` only sets `LO_FLAGS_AUTOCLEAR`, and the last close does the rest
//!   (`loop_clr_fd`, `lo_release`). A loop that isn't free can't be bound (`loop_configure`:
//!   `EBUSY`), nor its number removed (`loop_control_remove`).
//! - So a binding read through a descriptor stays until that descriptor closes, whoever asks for
//!   its end. The one exception is a caller of `LOOP_CLR_FD` that is alone on the device: 6.8
//!   unbinds it on the spot, 7.0 refuses its writes from then on. See [`Held::clear`].

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The kernel's loop devices; a fake in the tests.
pub(crate) trait Kernel: Send + Sync {
    /// Open `/dev/loopN`. `ENXIO` on 7.0 while the loop is being unbound.
    fn open(&self, dev: &str) -> io::Result<Box<dyn Held>>;
}

/// A loop device held open. Dropping it closes it, which writes the loop's pages back if nobody
/// else has it open: not for an async thread.
pub(crate) trait Held: Send + Sync {
    /// Device and inode number of the file the loop is bound to; `ENXIO` if to none. Once read, it
    /// holds until the drop.
    fn backing(&self) -> io::Result<(u64, u64)>;
    /// Unbind the loop when its last user closes it, this one included.
    fn clear(&self) -> io::Result<()>;
    /// Leave the loop bound when its last user closes it, as `losetup` makes one.
    fn stay(&self) -> io::Result<()>;
    /// Write the loop's pages to its image, also those that others wrote.
    fn write_out(&self) -> io::Result<()>;
}

pub(crate) struct Linux;

struct Open {
    dev: String,
    file: File,
}

impl Kernel for Linux {
    fn open(&self, dev: &str) -> io::Result<Box<dyn Held>> {
        Ok(Box::new(Open {
            dev: dev.to_string(),
            file: File::open(dev)?,
        }))
    }
}

/// `struct loop_info64` of `linux/loop.h`.
#[repr(C)]
struct LoopInfo64 {
    device: u64,
    inode: u64,
    rdevice: u64,
    offset: u64,
    sizelimit: u64,
    number: u32,
    encrypt_type: u32,
    encrypt_key_size: u32,
    flags: u32,
    file_name: [u8; 64],
    crypt_name: [u8; 64],
    encrypt_key: [u8; 32],
    init: [u64; 2],
}

/// `struct loop_config`.
#[repr(C)]
struct LoopConfig {
    fd: u32,
    block_size: u32,
    info: LoopInfo64,
    reserved: [u64; 8],
}

// `linux/loop.h`; the libc crate has none of them.
const LOOP_CLR_FD: u32 = 0x4C01;
const LOOP_SET_STATUS64: u32 = 0x4C04;
const LOOP_GET_STATUS64: u32 = 0x4C05;
const LOOP_CONFIGURE: u32 = 0x4C0A;
const LOOP_CTL_GET_FREE: u32 = 0x4C82;
const LO_FLAGS_AUTOCLEAR: u32 = 4;

/// Bind a free loop to `file`, open for reading and writing, and hold it from the first moment. It
/// goes when its last user closes it, so a crash leaves none behind.
///
/// `binding` is told each number before the kernel is asked for it, and `None` if it was refused.
pub(crate) fn bind(
    file: &File,
    name: &Path,
    binding: &dyn Fn(Option<&Path>),
) -> io::Result<(PathBuf, File)> {
    let control = File::options()
        .read(true)
        .write(true)
        .open("/dev/loop-control")?;
    // Others bind loops too: a number that was free a moment ago may be taken.
    for _ in 0..64 {
        // SAFETY: the descriptor is open; the request takes no argument.
        let n = unsafe { libc::ioctl(control.as_raw_fd(), LOOP_CTL_GET_FREE as _) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let dev = PathBuf::from(format!("/dev/loop{n}"));
        let held = match File::options().read(true).write(true).open(&dev) {
            Ok(f) => f,
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => continue,
            Err(e) => return Err(e),
        };
        // SAFETY: plain integers, for which all zeroes is a value.
        let mut c: LoopConfig = unsafe { std::mem::zeroed() };
        c.fd = file.as_raw_fd() as u32;
        c.info.flags = LO_FLAGS_AUTOCLEAR;
        // What `losetup` shows; cut off like its own, with a zero at the end.
        let name = name.as_os_str().as_bytes();
        let n = name.len().min(63);
        c.info.file_name[..n].copy_from_slice(&name[..n]);
        binding(Some(&dev));
        // SAFETY: the descriptor is open and the kernel reads one `loop_config`.
        if unsafe { libc::ioctl(held.as_raw_fd(), LOOP_CONFIGURE as _, &c) } == 0 {
            // Held for reading only: whenever a writer closes a device, udev looks into it.
            let reader = File::open(&dev)?;
            return Ok((dev, reader));
        }
        let e = io::Error::last_os_error();
        binding(None);
        if e.raw_os_error() != Some(libc::EBUSY) {
            return Err(e);
        }
    }
    Err(io::Error::new(io::ErrorKind::ResourceBusy, "no free loop"))
}

/// Device and inode number of the file an open loop is bound to.
pub(crate) fn backing(file: &File) -> io::Result<(u64, u64)> {
    status(file).map(|info| (info.device, info.inode))
}

/// Take `LO_FLAGS_AUTOCLEAR` from the open loop. It is one of the few flags the kernel lets go of again
/// (`LOOP_SET_STATUS_CLEARABLE_FLAGS`); size and offset stay, so no page is dropped.
///
/// Also while device-mapper has the loop, which claims it: the kernel asks for a claim of its own at most
/// for a new size or offset. Only 6.19-rc6 to rc8 asked for any change (08e136ebd193, taken back by
/// a6abd64e145c before 6.19). `EBUSY` there is an error like any other.
fn stay(file: &File) -> io::Result<()> {
    let mut info = status(file)?;
    if info.flags & LO_FLAGS_AUTOCLEAR == 0 {
        return Ok(());
    }
    info.flags &= !LO_FLAGS_AUTOCLEAR;
    // SAFETY: the descriptor is open, and the kernel reads one `loop_info64`.
    if unsafe { libc::ioctl(file.as_raw_fd(), LOOP_SET_STATUS64 as _, &info) } != 0 {
        return Err(io::Error::last_os_error());
    }
    match status(file)?.flags & LO_FLAGS_AUTOCLEAR {
        0 => Ok(()),
        _ => Err(io::Error::other("the loop still goes with its last user")),
    }
}

fn status(file: &File) -> io::Result<LoopInfo64> {
    // SAFETY: plain integers, for which all zeroes is a value.
    let mut info: LoopInfo64 = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open, and the kernel writes one `loop_info64` to `info`.
    let rc = unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            LOOP_GET_STATUS64 as _,
            &mut info as *mut LoopInfo64,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// Unbind the loop `dev`, held open as `file`, when its last user closes it.
pub(crate) fn clear(dev: &str, file: &File) -> io::Result<()> {
    // With a second open we are never alone on the device, so the loop stays whole until the
    // last close, which writes the pages back and then unbinds: all that its users wrote is in
    // the image. The number is still this loop's: we hold it.
    let _second = File::open(dev)?;
    // SAFETY: the descriptor is open; the request takes no argument.
    if unsafe { libc::ioctl(file.as_raw_fd(), LOOP_CLR_FD as _, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Held for Open {
    fn backing(&self) -> io::Result<(u64, u64)> {
        backing(&self.file)
    }

    fn clear(&self) -> io::Result<()> {
        clear(&self.dev, &self.file)
    }

    fn stay(&self) -> io::Result<()> {
        stay(&self.file)
    }

    fn write_out(&self) -> io::Result<()> {
        let all = libc::SYNC_FILE_RANGE_WAIT_BEFORE
            | libc::SYNC_FILE_RANGE_WRITE
            | libc::SYNC_FILE_RANGE_WAIT_AFTER;
        // SAFETY: the descriptor is open; a length of 0 is to the end.
        if unsafe { libc::sync_file_range(self.file.as_raw_fd(), 0, 0, all) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;
    use std::time::{Duration, Instant};

    /// A user writes and closes while we have the loop open; we then unbind it, alone on it. What
    /// was written is in the image. Run as `loop_full_cycle`, with `clear_keeps`.
    #[test]
    #[ignore = "needs root + losetup"]
    fn clear_keeps_what_was_written() {
        let img = std::env::temp_dir().join(format!("jkb-loop-clear-{}.img", std::process::id()));
        File::create(&img).unwrap().set_len(8 << 20).unwrap();
        let out = std::process::Command::new("losetup")
            .args(["--find", "--show", img.to_str().unwrap()])
            .output()
            .unwrap();
        let dev = String::from_utf8(out.stdout).unwrap().trim().to_string();
        // udev looks into a new loop; until it is done we wouldn't be alone.
        let _ = std::process::Command::new("udevadm")
            .args(["settle", "--timeout=10"])
            .status();
        let user = File::options().write(true).open(&dev).unwrap();
        let held = Linux.open(&dev).unwrap();
        user.write_all_at(&[7; 1 << 20], 4 << 20).unwrap();
        drop(user);
        held.clear().unwrap();
        drop(held);
        // It looks again after a writer has closed; the loop goes, its pages written, when it is done.
        let until = Instant::now() + Duration::from_secs(10);
        let left = loop {
            let left = Linux.open(&dev).and_then(|l| l.backing());
            if left.is_err() || Instant::now() > until {
                break left;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let mut got = vec![0; 1 << 20];
        let file = File::open(&img).unwrap();
        file.read_exact_at(&mut got, 4 << 20).unwrap();
        std::fs::remove_file(&img).unwrap();
        assert!(got.iter().all(|b| *b == 7), "lost what the user wrote");
        assert_eq!(left.unwrap_err().raw_os_error(), Some(libc::ENXIO));
    }

    /// The copier's loop goes with its last user, until it is told to stay.
    #[test]
    #[ignore = "needs root + losetup"]
    fn a_loop_that_stays_outlives_its_last_user() {
        let img = std::env::temp_dir().join(format!("jkb-loop-stay-{}.img", std::process::id()));
        File::create(&img).unwrap().set_len(8 << 20).unwrap();
        let file = File::options().read(true).write(true).open(&img).unwrap();
        for stays in [false, true] {
            let (dev, held) = bind(&file, &img, &|_| {}).unwrap();
            let dev = dev.to_str().unwrap();
            let ours = backing(&held).unwrap();
            if stays {
                Linux.open(dev).unwrap().stay().unwrap();
            }
            drop(held);
            // udev's look can keep it a little longer.
            let _ = std::process::Command::new("udevadm")
                .args(["settle", "--timeout=10"])
                .status();
            std::thread::sleep(Duration::from_millis(200));
            let now = Linux.open(dev).and_then(|l| l.backing()).ok();
            if stays {
                Linux.open(dev).unwrap().clear().unwrap();
            }
            assert_eq!(now == Some(ours), stays);
        }
        std::fs::remove_file(&img).unwrap();
    }
}

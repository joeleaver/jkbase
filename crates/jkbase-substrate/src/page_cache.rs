//! The host's page cache of one block device. Each device over an image has its own, so a VM that
//! changes devices must leave no unwritten page behind and find no page, which would be a stale one.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// `cachestat`, Linux 6.5; the libc crate lacks its structs. Where it is missing there is no move:
/// `mincore` can't tell whether a page is written.
const CACHESTAT: libc::c_long = 451;
/// `linux/fs.h`
const BLKFLSBUF: u32 = 0x1261;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pages {
    pub cached: u64,
    /// Not written, or being written.
    pub unwritten: u64,
}

pub(crate) fn pages(dev: &File) -> io::Result<Pages> {
    // Offset 0, length 0: to the end.
    let range = [0u64; 2];
    // cached, dirty, under writeback, evicted, recently evicted
    let mut out = [0u64; 5];
    // SAFETY: both are what the call reads and writes.
    let rc = unsafe {
        libc::syscall(
            CACHESTAT,
            dev.as_raw_fd(),
            range.as_ptr(),
            out.as_mut_ptr(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Pages {
        cached: out[0],
        unwritten: out[1] + out[2],
    })
}

/// Write the device's unwritten pages one level down, into the image's cache, and wait for that. No
/// disk flush: a pause doesn't wait for the platters.
pub(crate) fn push(dev: &File) -> io::Result<()> {
    push_range(dev, 0, 0)
}

/// How much is pushed between two looks at whether to stop.
const STEP: u64 = 16 << 20;

/// As [`push`], in steps, until `stop` is set. Whether it got to the end: if not, no step failed.
pub(crate) fn push_until(dev: &File, bytes: u64, stop: &AtomicBool) -> io::Result<bool> {
    for at in (0..bytes).step_by(STEP as usize) {
        if stop.load(Ordering::SeqCst) {
            return Ok(false);
        }
        push_range(dev, at, STEP)?;
    }
    Ok(true)
}

/// `len` 0: to the end.
fn push_range(dev: &File, at: u64, len: u64) -> io::Result<()> {
    let all = libc::SYNC_FILE_RANGE_WAIT_BEFORE
        | libc::SYNC_FILE_RANGE_WRITE
        | libc::SYNC_FILE_RANGE_WAIT_AFTER;
    // SAFETY: the descriptor is open.
    if unsafe { libc::sync_file_range(dev.as_raw_fd(), at as _, len as _, all) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Write back and forget every page of the device. Again if some come back, as any reader's do.
pub(crate) fn empty(dev: &File, wait: Duration) -> io::Result<()> {
    let until = Instant::now() + wait;
    while pages(dev)?.cached != 0 {
        if Instant::now() > until {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the device's cache doesn't stay empty",
            ));
        }
        // SAFETY: the descriptor is open; the request takes no argument.
        if unsafe { libc::ioctl(dev.as_raw_fd(), BLKFLSBUF as _, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if pages(dev)?.cached != 0 {
            // Each round costs every CPU something, and a reader needs time to go.
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    Ok(())
}

//! Reading a frozen disk for its copy: the image from its first byte to its last, holes as zeros,
//! what is written from the frozen device. On a blocking thread.
//!
//! - **Holes are found in the image, not the device**, by the host's own file map: nothing the
//!   guest wrote is looked at. The app runs on meanwhile, so a hole may be written to before it is
//!   reached: then it is read from the device, which still says zeros. The other way round never
//!   happens, as nothing punches holes in an image (docs/disk-backups-design.md, "Taking a copy").
//! - **The snapshot lives as long as this takes**, and every write of the app costs double until
//!   then. So the pace is [`DiskLimits::pace`], not the job's far lower one, and there is an end to
//!   it: a disk that takes longer than [`DiskLimits::reading`] isn't copied at all.
//! - **It makes way for a memory snapshot being written** to the same disks, whose app somebody may
//!   be waiting for: for its own app as long as that takes, for all others together
//!   [`DiskLimits::others`], or a tenant whose apps go to sleep all the time could keep everybody's
//!   disks from being copied.
//! - **It gives up before the disk is full** (P0-DISK-3): what the snapshot and the sealed file may
//!   still take was counted before it began, but others write too.

use super::disk_copy::{Devices, Whose};
use super::disk_limits::{DiskLimits, Room};
use jkbase_pace::ReadLimit;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

/// What `O_DIRECT` wants offsets, lengths and memory to be multiples of, on any disk here.
const ALIGN: usize = 4096;
/// Read at a time: 33 ms of the snapshot's life at 30 MB/s.
const CHUNK: usize = 1 << 20;
/// How often a reader that makes way looks again.
const LOOK: Duration = Duration::from_millis(20);

/// Why a reading was ended from here, or never begun, and not by an error of the disk's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ended {
    /// Nobody wants it any more.
    Unwanted,
    /// More is in use than could be read in time: trying again soon doesn't help.
    TooBig,
    /// It could have been read in time, and wasn't.
    TooLong,
    NoRoom,
    /// How much room is left couldn't be told.
    Unsure,
    /// The disk was read as fast as the sealed file was taken from us, and that was too slow.
    Unwritten,
}

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unwanted => "the copy isn't wanted any more",
            Self::TooBig => "the disk has more in use than can be read in the time a copy may take",
            Self::TooLong => "reading the disk took longer than a copy may take",
            Self::NoRoom => "this server's disk is too full for the copy",
            Self::Unsure => "how full this server's disk is can't be told",
            Self::Unwritten => {
                "the sealed file isn't written in time: the work dir's disk is too slow"
            }
        })
    }
}

impl std::error::Error for Ended {}

impl Ended {
    /// The one that ended the seal that failed with `e`, if any did.
    pub(super) fn of(e: &jkbase_backup::Error) -> Option<Self> {
        match e {
            jkbase_backup::Error::Source(e) => e.get_ref()?.downcast_ref().copied(),
            _ => None,
        }
    }
}

/// Ends the reading once dropped, or told to.
pub(super) struct Wanted {
    unwanted: Arc<AtomicBool>,
    reading: Arc<AtomicBool>,
}

impl Wanted {
    pub(super) fn no_more(&self) {
        self.unwanted.store(true, Relaxed);
    }

    /// Whether the reader is at the device, and not whoever takes what it read.
    pub(super) fn is_reading(&self) -> bool {
        self.reading.load(Relaxed)
    }
}

impl Drop for Wanted {
    fn drop(&mut self) {
        self.no_more();
    }
}

/// Where the next bytes come from, up to an offset.
#[derive(Clone, Copy)]
enum Run {
    Hole(u64),
    Data(u64),
}

/// `V` is the frozen device, a file but in tests.
pub(super) struct DiskReader<V = File> {
    pid: String,
    image: File,
    view: V,
    len: u64,
    /// The next byte to hand out.
    pos: u64,
    run: Run,
    /// Over-long by [`ALIGN`], so that an aligned [`CHUNK`] fits; `at` is where that begins.
    buf: Vec<u8>,
    at: usize,
    /// What of the chunk is still to hand out.
    left: std::ops::Range<usize>,
    pace: ReadLimit,
    unwanted: Arc<AtomicBool>,
    /// While [`Self::fill`] runs.
    reading: Arc<AtomicBool>,
    until: Instant,
    /// What is left of the time to make way for other apps' snapshots.
    others: Duration,
    devices: Arc<dyn Devices>,
    room: Room,
    /// What mustn't fill up: where the snapshot's area is, and the work dir.
    places: [PathBuf; 2],
    look_every: u64,
    since_look: u64,
}

impl DiskReader {
    /// Of `pid`'s disk as `view` has it, whose holes are `image`'s; and what keeps it going.
    pub(super) fn new(
        pid: &str,
        (image, view): (File, File),
        devices: Arc<dyn Devices>,
        limits: &DiskLimits,
        places: [PathBuf; 2],
    ) -> io::Result<(Self, Wanted)> {
        let device = io::Seek::seek(&mut &view, io::SeekFrom::End(0))?;
        Self::over(pid, (image, view, device), devices, limits, places)
    }
}

impl<V: FileExt> DiskReader<V> {
    /// [`DiskReader::new`], with the frozen device's length.
    fn over(
        pid: &str,
        (image, view, device): (File, V, u64),
        devices: Arc<dyn Devices>,
        limits: &DiskLimits,
        places: [PathBuf; 2],
    ) -> io::Result<(Self, Wanted)> {
        let len = image.metadata()?.len();
        // The keeper calls any other length bad.
        if len == 0 || !len.is_multiple_of(512) || device != len {
            return Err(io::Error::other(format!(
                "the image is {len} bytes long and its frozen device {device}"
            )));
        }
        let buf = vec![0; CHUNK + ALIGN];
        let at = buf.as_ptr().align_offset(ALIGN);
        let unwanted = Arc::new(AtomicBool::new(false));
        let reading = Arc::new(AtomicBool::new(false));
        let wanted = Wanted {
            unwanted: unwanted.clone(),
            reading: reading.clone(),
        };
        let reader = Self {
            pid: pid.to_string(),
            image,
            view,
            len,
            pos: 0,
            run: Run::Hole(0),
            buf,
            at,
            left: 0..0,
            pace: limits.pace.clone(),
            unwanted,
            reading,
            until: Instant::now() + limits.reading,
            others: limits.others,
            devices,
            room: limits.room.clone(),
            places,
            look_every: limits.look_every,
            since_look: 0,
        };
        Ok((reader, wanted))
    }

    pub(super) fn len(&self) -> u64 {
        self.len
    }

    /// What is at `pos`, by the image's file map: aligned, and never past the end.
    fn run_at(&self, pos: u64) -> io::Result<Run> {
        let align = ALIGN as u64;
        let end = |at: Option<u64>| at.map_or(self.len, |at| at.min(self.len));
        let data = end(self.seek(pos, libc::SEEK_DATA)?);
        // Down to a whole block, up for the end of data: at worst a few zeros are read.
        let data = if data == self.len {
            data
        } else {
            data / align * align
        };
        if data > pos {
            return Ok(Run::Hole(data));
        }
        let hole = end(self.seek(pos, libc::SEEK_HOLE)?);
        Ok(Run::Data(hole.next_multiple_of(align).min(self.len)))
    }

    /// `None` past the last there is of it.
    fn seek(&self, from: u64, whence: libc::c_int) -> io::Result<Option<u64>> {
        let from = libc::off_t::try_from(from).map_err(io::Error::other)?;
        // SAFETY: a seek on a descriptor we hold; its position is used by nothing else.
        let at = unsafe { libc::lseek(self.image.as_raw_fd(), from, whence) };
        if at >= 0 {
            return Ok(Some(at as u64));
        }
        match io::Error::last_os_error() {
            e if e.raw_os_error() == Some(libc::ENXIO) => Ok(None),
            e => Err(e),
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.unwanted.load(Relaxed) {
            return Err(io::Error::other(Ended::Unwanted));
        }
        if Instant::now() >= self.until {
            return Err(io::Error::other(Ended::TooLong));
        }
        Ok(())
    }

    /// Wait while a memory snapshot is written (module docs).
    fn make_way(&mut self) -> io::Result<()> {
        loop {
            self.check()?;
            match self.devices.memory_snapshot(&self.pid) {
                None => return Ok(()),
                Some(Whose::Own) => {}
                Some(Whose::Others) if self.others.is_zero() => return Ok(()),
                Some(Whose::Others) => self.others = self.others.saturating_sub(LOOK),
            }
            std::thread::sleep(LOOK);
        }
    }

    fn look_at_room(&mut self, read: u64) -> io::Result<()> {
        self.since_look += read;
        if self.since_look < self.look_every {
            return Ok(());
        }
        self.since_look = 0;
        for place in &self.places {
            let fs = (self.room)(place).map_err(|e| {
                warn!(project = %self.pid, place = %place.display(), error = %e,
                    "off-host disk copy: the room left can't be told");
                io::Error::other(Ended::Unsure)
            })?;
            if fs.free < fs.total / 10 {
                return Err(io::Error::other(Ended::NoRoom));
            }
        }
        Ok(())
    }

    /// The next chunk of data, `until` where it ends.
    fn fill(&mut self, until: u64) -> io::Result<()> {
        let want = (until - self.pos).min(CHUNK as u64);
        self.make_way()?;
        self.pace.take_blocking(want)?;
        // Always whole blocks: the device's end, not ours, cuts the last one short.
        let ask = (want as usize).next_multiple_of(ALIGN);
        let buf = &mut self.buf[self.at..self.at + ask];
        // Or the device refuses it, which on a lenient one no test would see.
        let aligned =
            buf.as_ptr().align_offset(ALIGN) == 0 && self.pos.is_multiple_of(ALIGN as u64);
        assert!(aligned, "an unaligned read of a frozen device");
        let got = loop {
            match self.view.read_at(buf, self.pos) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                r => break r?.min(want as usize),
            }
        };
        // One cut short elsewhere is read on from the last whole block.
        let whole = match self.pos + got as u64 == self.len {
            true => got,
            false => got / ALIGN * ALIGN,
        };
        if whole == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the frozen device ended early",
            ));
        }
        self.left = self.at..self.at + whole;
        self.look_at_room(whole as u64)
    }
}

impl<V: FileExt> Read for DiskReader<V> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.pos == self.len {
            return Ok(0);
        }
        if self.left.is_empty() {
            self.check()?;
            if let Run::Hole(end) | Run::Data(end) = self.run
                && end <= self.pos
            {
                self.run = self.run_at(self.pos)?;
            }
            match self.run {
                Run::Hole(end) => {
                    let n = out
                        .len()
                        .min(usize::try_from(end - self.pos).unwrap_or(usize::MAX));
                    out[..n].fill(0);
                    self.pos += n as u64;
                    return Ok(n);
                }
                Run::Data(end) => {
                    self.reading.store(true, Relaxed);
                    let filled = self.fill(end);
                    self.reading.store(false, Relaxed);
                    filled?;
                }
            }
        }
        let n = out.len().min(self.left.len());
        out[..n].copy_from_slice(&self.buf[self.left.start..self.left.start + n]);
        self.left.start += n;
        self.pos += n as u64;
        Ok(n)
    }
}

#[cfg(test)]
#[path = "disk_read_tests.rs"]
mod tests;

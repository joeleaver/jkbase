//! Device-mapper devices of one target each, by the kernel's own ioctls (`linux/dm-ioctl.h`).
//!
//! Not `dmsetup`: it waits for udev, and it can't tell udev to keep its probes off a device. These
//! devices show a tenant's disk, so every event carries the flags that say so.
//!
//! No call here suspends a device a VM runs on. [`fail`] swaps a table, for which the kernel suspends
//! and resumes the device within one ioctl; it is for the snapshot, whose only user is the copier.

use crate::{Result, SubstrateError};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

const NAME_LEN: usize = 128;
const HEAD: usize = std::mem::size_of::<Head>();
const SPEC: usize = std::mem::size_of::<Spec>();
/// Room for one target and its parameters.
const BUF: usize = 4096;

const CREATE: u8 = 3;
const REMOVE: u8 = 4;
const SUSPEND: u8 = 6;
const LOAD: u8 = 9;
const CLEAR: u8 = 10;
const TABLE: u8 = 12;

const READONLY: u32 = 1;
const STATUS_TABLE: u32 = 1 << 4;
const ACTIVE: u32 = 1 << 5;
const INACTIVE: u32 = 1 << 6;
const BUFFER_FULL: u32 = 1 << 8;
const SKIP_LOCKFS: u32 = 1 << 10;
const NOFLUSH: u32 = 1 << 11;
/// Asks for the waiting table in place of the active one.
const QUERY_INACTIVE: u32 = 1 << 12;

/// libdevmapper's flags for udev, in the upper half of an event's cookie: a real event (0x40), and no
/// dm links, subsystem, disk or other rules (1, 2, 4, 8). So nothing probes or links the contents.
const QUIET: u32 = (0x40 | 1 | 2 | 4 | 8) << 16;

/// `struct dm_ioctl`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Head {
    version: [u32; 3],
    data_size: u32,
    data_start: u32,
    target_count: u32,
    open_count: i32,
    flags: u32,
    event_nr: u32,
    padding: u32,
    dev: u64,
    name: [u8; NAME_LEN],
    uuid: [u8; 129],
    data: [u8; 7],
}

/// `struct dm_target_spec`; its parameters follow as a C string.
#[repr(C)]
#[derive(Clone, Copy)]
struct Spec {
    start: u64,
    length: u64,
    status: i32,
    next: u32,
    kind: [u8; 16],
}

/// A device's one target.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Target {
    pub sectors: u64,
    pub kind: String,
    pub params: String,
}

/// A device as the kernel has it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Device {
    /// Device number, which stays the device's while it exists.
    pub dev: u64,
    pub target: Target,
}

impl Device {
    /// Its node, which the kernel makes itself (devtmpfs). Checked to be this device's.
    pub(crate) fn node(&self) -> Result<PathBuf> {
        let path = PathBuf::from(format!("/dev/dm-{}", libc::minor(self.dev)));
        let m = std::fs::metadata(&path)?;
        if m.file_type().is_block_device() && m.rdev() == self.dev {
            return Ok(path);
        }
        Err(SubstrateError::Backend(format!(
            "{} is not the device asked for",
            path.display()
        )))
    }
}

/// An aligned request buffer: the head, then one target.
#[repr(C, align(8))]
struct Buf([u8; BUF]);

impl Buf {
    fn new(name: &str, flags: u32) -> io::Result<Box<Self>> {
        // The kernel would cut a longer name off, and that is another device's.
        if name.is_empty() || name.len() >= NAME_LEN || name.contains(['/', '\0']) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a device name: {name:?}"),
            ));
        }
        let mut b = Box::new(Buf([0; BUF]));
        let h = b.head();
        h.version = [4, 0, 0];
        h.data_size = BUF as u32;
        h.data_start = HEAD as u32;
        h.flags = flags;
        h.name[..name.len()].copy_from_slice(name.as_bytes());
        Ok(b)
    }

    fn head(&mut self) -> &mut Head {
        // SAFETY: the buffer is longer and as aligned as `Head`, which is plain integers.
        unsafe { &mut *self.0.as_mut_ptr().cast() }
    }

    fn put(&mut self, t: &Target) -> io::Result<()> {
        let end = HEAD + SPEC + t.params.len();
        if end >= BUF || t.kind.len() >= 16 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut kind = [0; 16];
        kind[..t.kind.len()].copy_from_slice(t.kind.as_bytes());
        let spec = Spec {
            start: 0,
            length: t.sectors,
            status: 0,
            next: 0,
            kind,
        };
        self.head().target_count = 1;
        // SAFETY: there is room for a `Spec` behind the head.
        unsafe {
            self.0
                .as_mut_ptr()
                .add(HEAD)
                .cast::<Spec>()
                .write_unaligned(spec)
        };
        self.0[HEAD + SPEC..end].copy_from_slice(t.params.as_bytes());
        Ok(())
    }

    /// The one target the kernel wrote.
    fn target(&mut self) -> Option<Target> {
        let h = *self.head();
        let at = h.data_start as usize;
        if h.target_count != 1 || h.flags & BUFFER_FULL != 0 || at + SPEC >= BUF {
            return None;
        }
        // SAFETY: the bounds were just checked.
        let s = unsafe { self.0.as_ptr().add(at).cast::<Spec>().read_unaligned() };
        if s.start != 0 {
            return None;
        }
        let text = |b: &[u8]| {
            let end = b.iter().position(|c| *c == 0)?;
            Some(std::str::from_utf8(&b[..end]).ok()?.trim().to_string())
        };
        Some(Target {
            sectors: s.length,
            kind: text(&s.kind)?,
            params: text(&self.0[at + SPEC..])?,
        })
    }

    fn call(&mut self, cmd: u8) -> io::Result<()> {
        let control = File::options()
            .read(true)
            .write(true)
            .open("/dev/mapper/control")?;
        // _IOWR(0xfd, cmd, struct dm_ioctl)
        let request = (3u32 << 30) | ((HEAD as u32) << 16) | (0xfd << 8) | cmd as u32;
        // SAFETY: the buffer is `data_size` long, and the kernel stays within that.
        if unsafe { libc::ioctl(control.as_raw_fd(), request as _, self.0.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Create `name` with `target`, active on return. Nothing of it is left if that fails.
pub(crate) fn create(name: &str, target: &Target, read_only: bool) -> Result<Device> {
    create_blank(name)?;
    let made = (|| -> Result<Device> {
        load(name, target, read_only)?;
        resume(name, 0)?;
        lookup(name)?.ok_or_else(|| SubstrateError::NotFound(name.to_string()))
    })();
    if made.is_err() {
        let _ = remove(name);
    }
    made
}

/// The first step of [`create`]: a device without a table.
pub(crate) fn create_blank(name: &str) -> io::Result<()> {
    Buf::new(name, 0)?.call(CREATE)
}

/// Give `name` a table that waits until it is swapped in.
pub(crate) fn load(name: &str, target: &Target, read_only: bool) -> io::Result<()> {
    let mut b = Buf::new(name, if read_only { READONLY } else { 0 })?;
    b.put(target)?;
    b.call(LOAD)
}

/// Make the table loaded last the device's. Without a new table this only resumes.
fn resume(name: &str, flags: u32) -> io::Result<()> {
    let mut b = Buf::new(name, flags)?;
    b.head().event_nr = QUIET;
    b.call(SUSPEND)
}

/// `name`'s device number and table; `None` if there is no such device. An error if its table isn't
/// exactly one active target with none waiting: not a device made here.
pub(crate) fn lookup(name: &str) -> Result<Option<Device>> {
    read(name, STATUS_TABLE)
}

/// As [`lookup`], with the target's status in place of its table.
pub(crate) fn status(name: &str) -> Result<Option<Device>> {
    read(name, 0)
}

/// Whether `name` exists and has no table at all, active or waiting.
pub(crate) fn is_blank(name: &str) -> Result<bool> {
    let mut b = Buf::new(name, 0)?;
    match b.call(TABLE) {
        Ok(()) => Ok(b.head().flags & (ACTIVE | INACTIVE) == 0),
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The table `name` was given and that was never swapped in, by a server killed in between. `None` if
/// there is none, or no device.
pub(crate) fn waiting(name: &str) -> Result<Option<Target>> {
    let mut b = Buf::new(name, STATUS_TABLE | QUERY_INACTIVE)?;
    match b.call(TABLE) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    if b.head().flags & INACTIVE == 0 {
        return Ok(None);
    }
    match b.target() {
        Some(t) => Ok(Some(t)),
        None => Err(SubstrateError::Backend(format!(
            "{name}: not one target waiting"
        ))),
    }
}

fn read(name: &str, flags: u32) -> Result<Option<Device>> {
    let mut b = Buf::new(name, flags)?;
    match b.call(TABLE) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let h = *b.head();
    if h.flags & ACTIVE != 0
        && h.flags & INACTIVE == 0
        && let Some(target) = b.target()
    {
        return Ok(Some(Device { dev: h.dev, target }));
    }
    Err(SubstrateError::Backend(format!(
        "{name}: not exactly one active target"
    )))
}

/// Give `name` a table on which every request fails, so that whoever reads it stops and what it was
/// built on is let go. Waits for requests in flight, writes nothing.
pub(crate) fn fail(name: &str, sectors: u64) -> Result<()> {
    load(name, &failing(sectors), true)?;
    if let Err(e) = resume(name, SKIP_LOCKFS | NOFLUSH) {
        // Else the table stays waiting, and every later look at the device is refused.
        clear_waiting(name)?;
        return Err(e.into());
    }
    Ok(())
}

/// The table on which every request fails.
pub(crate) fn failing(sectors: u64) -> Target {
    Target {
        sectors,
        kind: "error".to_string(),
        params: String::new(),
    }
}

/// Drop a table that was loaded and never swapped in. Fine if there is none, or no device.
pub(crate) fn clear_waiting(name: &str) -> Result<()> {
    match Buf::new(name, 0)?.call(CLEAR) {
        Err(e) if e.raw_os_error() != Some(libc::ENXIO) => Err(e.into()),
        _ => Ok(()),
    }
}

/// How many have `name` open.
pub(crate) fn openers(name: &str) -> Result<i32> {
    let mut b = Buf::new(name, 0)?;
    b.call(TABLE)?;
    Ok(b.head().open_count)
}

/// Remove `name`; fine if it is gone. `EBUSY` while anybody has it open.
pub(crate) fn remove(name: &str) -> io::Result<()> {
    let mut b = Buf::new(name, 0)?;
    b.head().event_nr = QUIET;
    match b.call(REMOVE) {
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => Ok(()),
        r => r,
    }
}

/// The names of all devices starting with `prefix`, for a sweep. From sysfs, as it needs no privilege.
pub(crate) fn names(prefix: &str) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(Path::new("/sys/block"))? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with("dm-") {
            continue;
        }
        match std::fs::read_to_string(entry.path().join("dm/name")) {
            Ok(n) if n.starts_with(prefix) => found.push(n.trim_end().to_string()),
            Ok(_) => {}
            // Removed while we looked. One that is just going answers EINVAL.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENODEV | libc::EINVAL)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_structs_are_the_kernels() {
        assert_eq!((HEAD, SPEC), (312, 40));
    }

    #[test]
    fn a_name_the_kernel_would_cut_off_is_refused() {
        assert!(Buf::new(&"x".repeat(127), 0).is_ok());
        for bad in ["", "a/b", "a\0b", &"x".repeat(128)] {
            assert!(Buf::new(bad, 0).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_target_is_read_as_it_was_written() {
        let t = Target {
            sectors: 2048,
            kind: "snapshot".into(),
            params: "7:1 7:2 N 128".into(),
        };
        let mut b = Buf::new("x", 0).unwrap();
        b.put(&t).unwrap();
        assert_eq!(b.target(), Some(t));
        b.head().target_count = 2;
        assert_eq!(b.target(), None);
    }
}

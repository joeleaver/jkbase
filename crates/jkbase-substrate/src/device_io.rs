//! What the kernel counts of the requests of the device a running VM's data disk is on. The device isn't
//! opened: whoever has it open could keep a loop bound that a copy or the next boot waits for.
//!
//! It blocks where the image's filesystem does: not for an async thread.

use crate::Result;
use crate::disk_copy::Copies;
use crate::loops::{identity, names};
use std::collections::BTreeSet;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

const DEVICES: &str = "/sys/dev/block";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIo {
    /// `major:minor`, by which two looks are told to be at the same device.
    pub number: String,
    /// It is the live device of a disk copy, not a loop.
    pub on_copy: bool,
    /// Requests completed since the device is there, of any kind.
    pub completed: u64,
    /// Of these, the writes. The guest's arrive in the host's cache and are counted when that is written.
    pub writes: u64,
    /// Requests that aren't completed yet.
    pub open: u64,
    /// The device takes requests and keeps them.
    pub is_suspended: bool,
}

/// Of the device over the image of `id` that process `pid` has open. `None` if it has none open.
pub fn of_vm(copies: &Copies, id: &str, pid: u32) -> Result<Option<DeviceIo>> {
    let mut open = BTreeSet::new();
    for fd in std::fs::read_dir(format!("/proc/{pid}/fd"))? {
        // Closed while we looked, or not a device.
        if let Ok(m) = std::fs::metadata(fd?.path())
            && m.file_type().is_block_device()
        {
            let (major, minor) = (libc::major(m.rdev()), libc::minor(m.rdev()));
            open.insert(format!("{major}:{minor}"));
        }
    }
    let live = copies.place().live(id);
    among(Path::new(DEVICES), &open, &live, &copies.img(id))
}

/// The writes that device number `dev` has completed since it is there.
pub(crate) fn writes_of(dev: u64) -> Result<u64> {
    let number = format!("{}:{}", libc::major(dev), libc::minor(dev));
    Ok(read(&Path::new(DEVICES).join(&number), &number, false)?.writes)
}

/// The one of `numbers` that is called `live` or, if none is, a loop on `img`.
fn among(
    devices: &Path,
    numbers: &BTreeSet<String>,
    live: &str,
    img: &Path,
) -> Result<Option<DeviceIo>> {
    let says = |number: &str, what: &str| {
        let said = std::fs::read_to_string(devices.join(number).join(what)).ok()?;
        Some(said.trim_end_matches('\n').to_string())
    };
    let is_live = |n: &&String| says(n, "dm/name").is_some_and(|name| name == live);
    if let Some(n) = numbers.iter().find(is_live) {
        return Ok(Some(read(&devices.join(n), n, true)?));
    }
    let mut want = None;
    for n in numbers {
        let Some(file) = says(n, "loop/backing_file") else {
            continue;
        };
        if want.is_none() {
            want = Some(identity(img)?);
        }
        if names(Path::new(&file), img, want) {
            return Ok(Some(read(&devices.join(n), n, false)?));
        }
    }
    Ok(None)
}

/// `Documentation/block/stat.rst`.
fn read(sys: &Path, number: &str, on_copy: bool) -> Result<DeviceIo> {
    let stat = std::fs::read_to_string(sys.join("stat"))?;
    let fields: Vec<u64> = stat
        .split_whitespace()
        .map_while(|f| f.parse().ok())
        .collect();
    let field = |n: usize| fields.get(n).copied().unwrap_or(0);
    if fields.len() < 11 {
        return Err(std::io::Error::other(format!("{number}: no counts of a device")).into());
    }
    let suspended = std::fs::read_to_string(sys.join("dm/suspended"));
    Ok(DeviceIo {
        number: number.into(),
        on_copy,
        // Reads, writes, and on newer kernels discards and flushes.
        completed: field(0) + field(4) + field(11) + field(15),
        writes: field(4),
        open: field(8),
        is_suspended: suspended.is_ok_and(|s| s.trim() == "1"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = " 5 0 40 1 20 0 160 9 3 10 10 2 0 0 0 1 0\n";

    struct Sys(tempfile::TempDir);

    impl Sys {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn device(&self, number: &str, file: &str, says: &str) {
            let path = self.0.path().join(number).join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, says).unwrap();
        }

        fn among(&self, numbers: &[&str]) -> Result<Option<DeviceIo>> {
            let numbers = numbers.iter().map(|n| n.to_string()).collect();
            among(self.0.path(), &numbers, "live:a", &self.img())
        }

        fn img(&self) -> std::path::PathBuf {
            self.0.path().join("a.img")
        }
    }

    #[test]
    fn the_vms_own_loop_is_read() {
        let sys = Sys::new();
        std::fs::write(sys.img(), "").unwrap();
        let other = sys.0.path().join("b.img");
        std::fs::write(&other, "").unwrap();
        sys.device(
            "7:1",
            "loop/backing_file",
            &format!("{}\n", other.display()),
        );
        sys.device("7:1", "stat", STAT);
        assert_eq!(sys.among(&["7:1", "8:0"]).unwrap(), None);
        assert_eq!(sys.among(&[]).unwrap(), None);
        sys.device(
            "7:2",
            "loop/backing_file",
            &format!("{}\n", sys.img().display()),
        );
        sys.device("7:2", "stat", STAT);
        let io = sys.among(&["7:1", "7:2"]).unwrap().unwrap();
        let want = DeviceIo {
            number: "7:2".into(),
            on_copy: false,
            completed: 5 + 20 + 2 + 1,
            writes: 20,
            open: 3,
            is_suspended: false,
        };
        assert_eq!(io, want);
        // What can't be read is an error, not an idle device.
        sys.device("7:2", "stat", "5 0 40\n");
        assert!(sys.among(&["7:2"]).is_err());
    }

    #[test]
    fn a_copys_live_device_goes_before_the_loop() {
        let sys = Sys::new();
        std::fs::write(sys.img(), "").unwrap();
        sys.device("7:2", "loop/backing_file", sys.img().to_str().unwrap());
        sys.device("7:2", "stat", STAT);
        // An older kernel's eleven.
        sys.device("252:4", "stat", "1 0 0 0 2 0 0 0 1 0 0\n");
        sys.device("252:4", "dm/name", "live:b\n");
        sys.device("252:4", "dm/suspended", "1\n");
        assert!(!sys.among(&["252:4", "7:2"]).unwrap().unwrap().on_copy);
        sys.device("252:4", "dm/name", "live:a\n");
        let io = sys.among(&["252:4", "7:2"]).unwrap().unwrap();
        assert!(io.on_copy && io.is_suspended);
        assert_eq!((io.completed, io.writes, io.open), (3, 2, 1));
    }
}

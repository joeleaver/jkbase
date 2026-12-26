//! Files with holes, such as the images of data disks.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::Path;

/// Read and written at once.
const CHUNK: usize = 1 << 20;
/// Written out before more is read, so that the last sync is a short one, and the host's memory
/// isn't filled with one disk.
const SYNC_EVERY: u64 = 64 << 20;

/// `lseek(fd, from, whence)` for `SEEK_DATA`/`SEEK_HOLE`: `None` past the last data (`ENXIO`).
pub(crate) fn seek(fd: RawFd, from: u64, whence: libc::c_int) -> io::Result<Option<u64>> {
    let from = libc::off_t::try_from(from).map_err(io::Error::other)?;
    // SAFETY: lseek on a file descriptor this function's caller owns for the call's duration.
    let r = unsafe { libc::lseek(fd, from, whence) };
    if r < 0 {
        let e = io::Error::last_os_error();
        return if e.raw_os_error() == Some(libc::ENXIO) {
            Ok(None)
        } else {
            Err(e)
        };
    }
    Ok(Some(r as u64))
}

/// Copy the bytes of `from`, which nobody writes to, into the new file `to`, holes as holes. After
/// an `Ok` they are on the disk for good; the name of `to` is the caller's to sync. `go_on` is asked
/// before each chunk: on a no, it ends with an `Err` and `to` stays as it is.
pub(crate) fn copy(from: &Path, to: &Path, go_on: impl Fn() -> bool) -> io::Result<()> {
    let from = File::open(from)?;
    let md = from.metadata()?;
    let to = File::create_new(to)?;
    to.set_permissions(md.permissions())?;
    // First of all: from now on the file says how much it may take.
    to.set_len(md.len())?;
    let mut buf = vec![0u8; CHUNK];
    let (mut at, mut unsynced) = (0, 0);
    while at < md.len() {
        let Some(data) = seek(from.as_raw_fd(), at, libc::SEEK_DATA)? else {
            break; // only a hole remains
        };
        let end = seek(from.as_raw_fd(), data, libc::SEEK_HOLE)?;
        let end = end.unwrap_or(md.len()).min(md.len());
        at = data;
        while at < end {
            if !go_on() {
                return Err(io::Error::other("the copy was called off"));
            }
            let n = (end - at).min(CHUNK as u64) as usize;
            from.read_exact_at(&mut buf[..n], at)?;
            to.write_all_at(&buf[..n], at)?;
            at += n as u64;
            unsynced += n as u64;
            if unsynced >= SYNC_EVERY {
                to.sync_data()?;
                unsynced = 0;
            }
        }
    }
    to.sync_all()?;
    if from.metadata()?.len() != md.len() {
        return Err(io::Error::other("the file changed while it was copied"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::MetadataExt;

    /// Data at its beginning, in the middle and at its very end, with holes between.
    fn image(path: &Path, len: u64) {
        let file = File::create(path).unwrap();
        file.set_len(len).unwrap();
        file.write_all_at(&[1; 5000], 0).unwrap();
        file.write_all_at(&vec![2; 3 * CHUNK + 7], 8 << 20).unwrap();
        file.write_all_at(&[3; 9], len - 9).unwrap();
    }

    #[test]
    fn a_copy_has_every_byte_and_the_holes() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        image(&from, (64 << 20) + 13);
        copy(&from, &to, || true).unwrap();
        assert!(std::fs::read(&from).unwrap() == std::fs::read(&to).unwrap());
        assert!(std::fs::metadata(&to).unwrap().blocks() * 512 < 16 << 20);
        assert!(copy(&from, &to, || true).is_err(), "never over a file");
    }

    #[test]
    fn a_file_of_nothing_but_a_hole_or_of_nothing_at_all_is_copied() {
        let dir = tempfile::tempdir().unwrap();
        for len in [0, 3 << 20] {
            let (from, to) = (dir.path().join("from"), dir.path().join(len.to_string()));
            File::create(&from).unwrap().set_len(len).unwrap();
            copy(&from, &to, || true).unwrap();
            assert_eq!(std::fs::metadata(&to).unwrap().len(), len);
        }
    }

    #[test]
    fn it_ends_within_a_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        image(&from, 64 << 20);
        let asked = Cell::new(0);
        let twice = || {
            asked.set(asked.get() + 1);
            asked.get() <= 2
        };
        assert!(copy(&from, &to, twice).is_err());
        assert_eq!(asked.get(), 3);
        assert!(copy(&dir.path().join("none"), &from, || true).is_err());
    }

    #[test]
    fn a_file_that_grows_meanwhile_isnt_called_copied() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        image(&from, 16 << 20);
        let grows = || {
            let file = File::options().write(true).open(&from).unwrap();
            file.set_len(17 << 20).is_ok()
        };
        assert!(copy(&from, &to, grows).is_err());
    }
}

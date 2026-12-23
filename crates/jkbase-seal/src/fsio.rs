//! The few filesystem moves that touch secrets or plaintext, done so a crash, a retry or a
//! hostile neighbour can't leave a readable, partial or swapped file behind.
//!
//! - Secret files are read through **one** `O_NOFOLLOW` handle that is `fstat`ed and then read,
//!   so a symlink swapped in between a check and a read can't redirect us.
//! - New files are written to a private (0600 / 0400) sibling temp file, fsynced, then
//!   `link(2)`ed into place — which, unlike `rename`, refuses to replace an existing file — and
//!   the directory is fsynced. So the destination directory must support hard links (any
//!   ordinary Linux filesystem; not vfat/exFAT or some FUSE/network mounts). A crash leaves at most a stray `.…-<random>` temp file, never a
//!   half-written destination that blocks every retry.

use crate::{ObjectId, Result, SealError};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// Read a secret file, refusing a symlink, a non-regular file, one that group or others can
/// read or write, or one not owned by this process's effective user. Key files are tiny; more
/// than 64 KiB is refused rather than read.
pub(crate) fn read_private_file(path: &Path) -> Result<Zeroizing<String>> {
    let unsafe_file = |why: String| SealError::UnsafeKeyFile {
        path: path.display().to_string(),
        why,
    };
    let f = OpenOptions::new()
        .read(true)
        // O_NONBLOCK: a FIFO planted at the path must not hang us before the type check.
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP) => unsafe_file("a symlink (refused)".into()),
            _ => SealError::Io(e),
        })?;
    let meta = f.metadata()?;
    if !meta.file_type().is_file() {
        return Err(unsafe_file("not a regular file".into()));
    }
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(unsafe_file(format!(
            "mode {mode:04o} lets group or others in"
        )));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(unsafe_file(format!(
            "owned by uid {}, but must be owned by the user this runs as, uid {euid}",
            meta.uid()
        )));
    }
    let mut text = Zeroizing::new(String::new());
    f.take(64 * 1024 + 1).read_to_string(&mut text)?;
    if text.len() > 64 * 1024 {
        return Err(unsafe_file("larger than any key file".into()));
    }
    Ok(text)
}

/// A random hidden name beside `dst`, independent of `dst`'s own (so any valid `dst` name
/// works, however long).
fn temp_sibling(dst: &Path) -> PathBuf {
    dst.with_file_name(format!(".jkseal-{}.tmp", ObjectId::random()))
}

fn sync_parent(path: &Path) -> Result<()> {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Write a new file at `dst` with `mode`, through `fill`. `dst` appears only once `fill`
/// succeeded and the data is on disk, and never replaces an existing file (`AlreadyExists`).
/// On any error nothing this call made is left at `dst`, and the temp file is removed (if even
/// that fails, the error says so: the temp file then holds the data, at `mode`).
pub(crate) fn write_new<T>(
    dst: &Path,
    mode: u32,
    fill: impl FnOnce(&mut BufWriter<File>) -> Result<T>,
) -> Result<T> {
    let tmp = temp_sibling(dst);
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_CLOEXEC)
        .open(&tmp)?;
    let mut w = BufWriter::new(f);
    let done = fill(&mut w).and_then(|out| {
        w.flush()?;
        w.get_ref().sync_all()?;
        std::fs::hard_link(&tmp, dst).map_err(|e| match e.raw_os_error() {
            Some(libc::EPERM | libc::EOPNOTSUPP) => SealError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "{}: the filesystem must support hard links: {e}",
                    dst.display()
                ),
            )),
            _ => SealError::Io(e),
        })?;
        Ok(out)
    });
    let removed = std::fs::remove_file(&tmp);
    let out = done?;
    // From here `dst` is ours: on any failure, take it away again before reporting.
    let finished = removed
        .map_err(|e| {
            SealError::Io(std::io::Error::new(
                e.kind(),
                format!("could not remove temp file {}: {e}", tmp.display()),
            ))
        })
        .and_then(|()| sync_parent(dst));
    if let Err(e) = finished {
        let _ = std::fs::remove_file(dst);
        return Err(e);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn write_new_is_private_and_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("out");
        write_new(&p, 0o600, |w| Ok(w.write_all(b"one")?)).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"one");
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let again = write_new(&p, 0o600, |w| Ok(w.write_all(b"two")?)).unwrap_err();
        assert!(matches!(again, SealError::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read(&p).unwrap(), b"one");
        // A failing fill leaves nothing, not even the temp file.
        let q = dir.path().join("failed");
        write_new(&q, 0o600, |w| {
            w.write_all(b"partial")?;
            Err::<(), _>(SealError::Auth)
        })
        .unwrap_err();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn read_private_file_refuses_unsafe_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("k");
        write_new(&p, 0o400, |w| Ok(w.write_all(b"secret\n")?)).unwrap();
        assert_eq!(&*read_private_file(&p).unwrap(), "secret\n");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(matches!(
            read_private_file(&link),
            Err(SealError::UnsafeKeyFile { .. })
        ));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o440)).unwrap();
        assert!(matches!(
            read_private_file(&p),
            Err(SealError::UnsafeKeyFile { .. })
        ));
        assert!(matches!(
            read_private_file(dir.path()),
            Err(SealError::UnsafeKeyFile { .. })
        ));
        // A FIFO neither hangs nor passes.
        let fifo = dir.path().join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(matches!(
            read_private_file(&fifo),
            Err(SealError::UnsafeKeyFile { .. })
        ));
        // A destination name near NAME_MAX still works.
        let long = dir.path().join("x".repeat(250));
        write_new(&long, 0o600, |w| Ok(w.write_all(b"ok")?)).unwrap();
    }
}

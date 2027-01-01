//! The end of a chroot whose VM is proven dead: what the VM's gid could open is root's alone again,
//! its device node is nobody's, nothing is mounted any more, and only then the tree goes.
//!
//! P0-JAIL-CLEAR: the VMM may have been the attacker's. Every directory is entered by descriptor and
//! never through a link, only files a jail's gid was given are given back (the others are the layers
//! all VMs share), and with anything still mounted nothing is removed: that would empty what is
//! mounted.

use super::staging::Chown;
use super::{FIRST_UID, ram};
use crate::vm::data_drive::{Own, chown, look_at, own, set_mode, take_away};
use anyhow::{Context, Result, ensure};
use std::fs::{File, Metadata};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The files of one VM alone, by their directories in the chroot.
const PRIVATE: [(&str, &[&str]); 2] = [
    ("drives", &["metadata"]),
    (
        "snap",
        &["from.snapshot", "from.mem", "to.snapshot", "to.mem"],
    ),
];

/// A directory itself, never what a link of its name leads to.
pub(super) struct Dir {
    pub(super) fd: File,
}

impl Dir {
    /// `None` if there is none of that name.
    pub(super) fn open(path: &Path) -> Result<Option<Self>> {
        let fd = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path);
        match fd {
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                Ok(None)
            }
            fd => Ok(Some(Self {
                fd: fd.with_context(|| format!("enter {}", path.display()))?,
            })),
        }
    }

    pub(super) fn below(&self, name: &str) -> Result<Option<Self>> {
        Self::open(&self.path(name))
    }

    /// The entry `name`, by our descriptor: good while `self` lives.
    pub(super) fn path(&self, name: &str) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.fd.as_raw_fd())).join(name)
    }
}

/// What only root can do, or only a real mount shows.
pub(super) struct Acts<'a> {
    pub(super) chown: Chown<'a>,
    pub(super) own: Own<'a>,
    /// Whether a file is one that a jail's gid was given.
    pub(super) given: &'a dyn Fn(&Metadata) -> bool,
    pub(super) mountinfo: &'a dyn Fn() -> std::io::Result<Vec<u8>>,
    pub(super) unmount: &'a dyn Fn(&Path) -> std::io::Result<()>,
}

/// Remove the chroot `dir` (`<base>/<firecracker>/<id>`), if there is one. **Only once its cgroup is
/// proven empty.** After an error it can be tried again.
pub(super) fn clear(dir: &Path) -> Result<()> {
    clear_by(
        dir,
        &Acts {
            chown: &chown,
            own: &own,
            given: &|m| m.gid() >= FIRST_UID,
            mountinfo: &|| std::fs::read("/proc/self/mountinfo"),
            unmount: &unmount,
        },
    )
}

pub(super) fn clear_by(dir: &Path, acts: &Acts) -> Result<()> {
    if Dir::open(dir)?.is_none() {
        return Ok(());
    }
    // As the kernel lists mounts.
    let dir = &std::fs::canonicalize(dir)?;
    let root = dir.join("root");
    if let Some(root) = Dir::open(&root)? {
        for (name, files) in PRIVATE {
            let Some(dir) = root.below(name)? else {
                continue;
            };
            for file in files {
                give_back(&dir.path(file), acts).with_context(|| format!("take {file} back"))?;
            }
        }
        if let Some(drives) = root.below("drives")? {
            take_away(&drives.path("data"), acts.own)?;
        }
    }
    // Whoever still reads them, our own copy to the disk perhaps, keeps no RAM by it.
    if let Some(files) = ram::RamFiles::find(&root)? {
        ram::empty_aside(files);
    }
    let mounted = || Ok::<_, anyhow::Error>(mounts_in(&(acts.mountinfo)()?, dir));
    // The last one first: it may be on top of another, or in it.
    for at in mounted()?.iter().rev() {
        (acts.unmount)(at).with_context(|| format!("unmount {}", at.display()))?;
    }
    let left = mounted()?;
    ensure!(left.is_empty(), "still mounted: {left:?}");
    std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))
}

/// Make a private file root's alone again, before the gid can be another VM's.
fn give_back(path: &Path, acts: &Acts) -> Result<()> {
    let Some(file) = look_at(path)? else {
        return Ok(());
    };
    let meta = file.metadata()?;
    if meta.is_file() && (acts.given)(&meta) {
        set_mode(&file, 0o600)?;
        // Last: by the gid the next try finds it if this one ends here.
        (acts.chown)(&file, 0, 0)?;
    }
    Ok(())
}

/// Out of the tree at once, though a reader of ours may still have a file of it open. No process of the
/// VM's is left that could.
fn unmount(at: &Path) -> std::io::Result<()> {
    let at = std::ffi::CString::new(at.as_os_str().as_encoded_bytes())?;
    // SAFETY: a NUL-terminated path that outlives the call.
    if unsafe { libc::umount2(at.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// The mount points in and below `dir` in a `/proc/<pid>/mountinfo`, in its order.
pub(super) fn mounts_in(mountinfo: &[u8], dir: &Path) -> Vec<PathBuf> {
    mountinfo
        .split(|b| *b == b'\n')
        .filter_map(|line| line.split(|b| *b == b' ').nth(4))
        .map(unescape)
        .filter(|at| at.starts_with(dir))
        .collect()
}

/// The kernel writes a space, a tab, a newline and a backslash as `\` and three octal digits.
fn unescape(field: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&b, after)) = rest.split_first() {
        let code = (b == b'\\')
            .then(|| after.get(..3))
            .flatten()
            .and_then(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 8).ok());
        out.push(code.unwrap_or(b));
        rest = if code.is_some() { &after[3..] } else { after };
    }
    std::ffi::OsString::from_vec(out).into()
}

#[cfg(test)]
#[path = "clear_tests.rs"]
mod tests;

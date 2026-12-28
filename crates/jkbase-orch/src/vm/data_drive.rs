//! By which path a VM's Firecracker opens its data disk: the device's own, or, jailed, one that is
//! always the same.

use super::VmInstance;
use crate::jailer::chown_to;
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The data drive of a VM, for whoever moves it without the [`VmInstance`] at hand. The default is that
/// of a VM that isn't jailed.
#[derive(Debug, Clone, Default)]
pub struct DataDrive(Option<Node>);

/// A jailed VM's own node for the block device its disk is attached as, so the device's node in `/dev`
/// stays root's. A snapshot names the disk by this path too, so a restored VM opens what is attached
/// *now*, with nothing to repoint.
#[derive(Debug, Clone)]
struct Node {
    /// In a directory that is root's: the VMM can put nothing else there.
    path: PathBuf,
    uid: u32,
}

/// Chroot-relative.
const INSIDE: &str = "drives/data";

impl DataDrive {
    pub(super) fn jailed(chroot_root: &Path, uid: u32) -> Self {
        Self(Some(Node {
            path: chroot_root.join(INSIDE),
            uid,
        }))
    }

    pub fn is_jailed(&self) -> bool {
        self.0.is_some()
    }

    /// Have the VM's Firecracker find `dev`, and say by which path. What it has open stays, so nothing
    /// changes for the VM before it is told to open that path. After an error the path leads where it
    /// did.
    pub fn seen_as(&self, dev: &Path) -> Result<PathBuf> {
        let Some(node) = &self.0 else {
            return Ok(dev.to_path_buf());
        };
        let meta = std::fs::metadata(dev).with_context(|| format!("stat {}", dev.display()))?;
        ensure!(
            meta.file_type().is_block_device(),
            "{} is not a block device",
            dev.display()
        );
        replace(&node.path, &give, |new| {
            let c = std::ffi::CString::new(new.as_os_str().as_encoded_bytes())?;
            // SAFETY: `c` is a NUL-terminated path that outlives the call.
            if unsafe { libc::mknod(c.as_ptr(), libc::S_IFBLK | 0o600, meta.rdev()) } != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("mknod {}", new.display()));
            }
            chown_to(new, node.uid, node.uid)
        })?;
        Ok(INSIDE.into())
    }

    /// Leave nothing in the jail that leads to a device, before the device goes and its number can be
    /// another's. What the VM has open stays. Nothing to do for a VM that isn't jailed.
    pub fn remove(&self) -> Result<()> {
        self.0.as_ref().map_or(Ok(()), |node| take_away(&node.path))
    }

    /// As [`remove`](Self::remove), in a jail whose VM isn't known here.
    pub fn remove_in(chroot_root: &Path) -> Result<()> {
        take_away(&chroot_root.join(INSIDE))
    }
}

fn take_away(path: &Path) -> Result<()> {
    disowned(path, &give, || {
        super::jailed::remove_if_there(path).context("the jail's data drive")
    })
}

/// Give what `file` is open on to the user `uid`.
fn give(file: &File, uid: u32) -> Result<()> {
    // SAFETY: the descriptor is open and the path is an empty string: the file itself is meant.
    let rc = unsafe {
        libc::fchownat(
            file.as_raw_fd(),
            c"".as_ptr(),
            uid,
            uid,
            libc::AT_EMPTY_PATH,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("change a node's owner");
    }
    Ok(())
}

/// Do `act`, which takes the node at `path` from there, once that node is root's. Its name isn't all
/// that leads to a node: a VMM that kept a hard link or a path descriptor would open it again by that.
/// If `act` fails, the node is the VMM's as before.
fn disowned(
    path: &Path,
    give: &dyn Fn(&File, u32) -> Result<()>,
    act: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // A path descriptor: nothing opens the device.
    let old = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path);
    let old = match old {
        Err(e) if e.kind() == ErrorKind::NotFound => return act(),
        old => old.with_context(|| format!("look at {}", path.display()))?,
    };
    let uid = old.metadata()?.uid();
    give(&old, 0)?;
    act().inspect_err(|_| {
        let _ = give(&old, uid);
    })
}

/// Put what `make` makes in the place of `path`, whole or not at all.
fn replace(
    path: &Path,
    give: &dyn Fn(&File, u32) -> Result<()>,
    make: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let new = path.with_extension("new");
    // A server that died here left it.
    super::jailed::remove_if_there(&new)?;
    let done = make(&new).and_then(|()| {
        disowned(path, give, || {
            std::fs::rename(&new, path).with_context(|| format!("replace {}", path.display()))
        })
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    done
}

impl VmInstance {
    pub fn data_drive(&self) -> DataDrive {
        self.jail
            .as_ref()
            .map_or_else(DataDrive::default, |jail| jail.data_drive())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vm_without_a_jail_sees_the_device_itself() {
        let dev = Path::new("/dev/mapper/some:device");
        assert_eq!(DataDrive::default().seen_as(dev).unwrap(), dev);
        assert!(!DataDrive::default().is_jailed());
        assert!(DataDrive::jailed(Path::new("/jail"), 200_002).is_jailed());
    }

    #[test]
    fn a_node_is_replaced_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        let new = dir.path().join("data.new");
        let write = |what: &'static str| move |p: &Path| Ok(std::fs::write(p, what)?);
        // Only root can give a file away.
        let kept = |_: &File, _| Ok(());
        let is = |what| assert_eq!(std::fs::read_to_string(&path).unwrap(), what);
        replace(&path, &kept, write("a")).unwrap();
        is("a");
        std::fs::write(&new, "a dead server's").unwrap();
        // As `mknod` does, it refuses a path that is taken.
        let fresh = |p: &Path| std::fs::File::create_new(p).map(drop).map_err(Into::into);
        replace(&path, &kept, fresh).unwrap();
        is("");
        replace(&path, &kept, write("b")).unwrap();
        let fails = |p: &Path| {
            std::fs::write(p, "half")?;
            anyhow::bail!("chown")
        };
        assert!(replace(&path, &kept, fails).is_err());
        is("b");
        assert!(!new.exists());
    }

    /// The old node is root's before its name is gone, and the VMM's again if the name stays.
    #[test]
    fn a_node_is_taken_from_the_vmm_with_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data");
        std::fs::write(&path, "a").unwrap();
        let me = std::fs::metadata(&path).unwrap().uid();
        let said = std::cell::RefCell::new(Vec::new());
        let give = |f: &File, uid| {
            let there =
                std::fs::metadata(&path).is_ok_and(|m| m.ino() == f.metadata().unwrap().ino());
            said.borrow_mut().push((uid, there));
            Ok(())
        };
        let make = |p: &Path| Ok(std::fs::write(p, "b")?);
        replace(&path, &give, make).unwrap();
        assert_eq!(said.take(), [(0, true)]);
        assert!(disowned(&path, &give, || anyhow::bail!("rename")).is_err());
        assert_eq!(said.take(), [(0, true), (me, true)]);
        // One that can't be taken away keeps its name, and nothing takes its place.
        let refused = |_: &File, _| anyhow::bail!("chown");
        assert!(replace(&path, &refused, |p| Ok(std::fs::write(p, "c")?)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "b");
        disowned(&path, &give, || Ok(std::fs::remove_file(&path)?)).unwrap();
        assert_eq!(said.take(), [(0, true)]);
        // Nothing there is nothing to take.
        disowned(&path, &give, || Ok(())).unwrap();
        assert!(said.take().is_empty());
    }

    #[test]
    fn a_jail_without_a_node_has_nothing_removed() {
        let dir = tempfile::tempdir().unwrap();
        DataDrive::default().remove().unwrap();
        DataDrive::jailed(dir.path(), 200_002).remove().unwrap();
        DataDrive::remove_in(dir.path()).unwrap();
    }

    #[test]
    #[ignore = "needs root: mknod and a block device"]
    fn a_jailed_vms_path_leads_to_the_device_named_last() {
        let sh = |c: &str| {
            let out = std::process::Command::new("sh").args(["-c", c]).output();
            String::from_utf8(out.unwrap().stdout).unwrap()
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("drives")).unwrap();
        let drive = DataDrive::jailed(dir.path(), 200_002);
        let node = dir.path().join(INSIDE);
        let kept = dir.path().join("kept");
        for n in ["1", "2", "1"] {
            let img = dir.path().join(n);
            std::fs::write(&img, [0; 4096]).unwrap();
            let dev = sh(&format!("losetup -f --show {}", img.display()));
            let dev = Path::new(dev.trim());
            let _ = std::fs::remove_file(&kept);
            let linked = std::fs::hard_link(&node, &kept).is_ok();
            let seen = drive.seen_as(dev);
            if linked {
                assert_eq!(
                    std::fs::metadata(&kept).unwrap().uid(),
                    0,
                    "a kept link opens"
                );
            }
            let (want, got) = (std::fs::metadata(dev), std::fs::metadata(&node));
            sh(&format!("losetup -d {}", dev.display()));
            assert_eq!(seen.unwrap(), Path::new(INSIDE));
            let got = got.unwrap();
            assert_eq!(got.rdev(), want.unwrap().rdev());
            assert_eq!((got.uid(), got.mode() & 0o777), (200_002, 0o600));
        }
        assert!(drive.seen_as(&dir.path().join("1")).is_err(), "a file");
        std::fs::remove_file(&kept).unwrap();
        std::fs::hard_link(&node, &kept).unwrap();
        drive.remove().unwrap();
        assert!(!node.exists());
        assert_eq!(std::fs::metadata(&kept).unwrap().uid(), 0);
    }
}

//! By which path a VM's Firecracker opens its data disk: the device's own, or, jailed, one that is
//! always the same.

use super::VmInstance;
use crate::jailer::chown_to;
use anyhow::{Context, Result, ensure};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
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
        replace(&node.path, |new| {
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
}

/// Put what `make` makes in the place of `path`, whole or not at all.
fn replace(path: &Path, make: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let new = path.with_extension("new");
    // A server that died here left it.
    super::jailed::remove_if_there(&new)?;
    let done = make(&new).and_then(|()| {
        std::fs::rename(&new, path).with_context(|| format!("replace {}", path.display()))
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
        let is = |what| assert_eq!(std::fs::read_to_string(&path).unwrap(), what);
        replace(&path, write("a")).unwrap();
        is("a");
        std::fs::write(&new, "a dead server's").unwrap();
        // As `mknod` does, it refuses a path that is taken.
        let fresh = |p: &Path| std::fs::File::create_new(p).map(drop).map_err(Into::into);
        replace(&path, fresh).unwrap();
        is("");
        replace(&path, write("b")).unwrap();
        let fails = |p: &Path| {
            std::fs::write(p, "half")?;
            anyhow::bail!("chown")
        };
        assert!(replace(&path, fails).is_err());
        is("b");
        assert!(!new.exists());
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
        for n in ["1", "2", "1"] {
            let img = dir.path().join(n);
            std::fs::write(&img, [0; 4096]).unwrap();
            let dev = sh(&format!("losetup -f --show {}", img.display()));
            let dev = Path::new(dev.trim());
            let seen = drive.seen_as(dev);
            let (want, got) = (std::fs::metadata(dev), std::fs::metadata(&node));
            sh(&format!("losetup -d {}", dev.display()));
            assert_eq!(seen.unwrap(), Path::new(INSIDE));
            let got = got.unwrap();
            assert_eq!(got.rdev(), want.unwrap().rdev());
            assert_eq!((got.uid(), got.mode() & 0o777), (200_002, 0o600));
        }
        assert!(drive.seen_as(&dir.path().join("1")).is_err(), "a file");
    }
}

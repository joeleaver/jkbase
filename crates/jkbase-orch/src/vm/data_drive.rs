//! By which path a VM's Firecracker opens its data disk: the device's own, or, jailed, one that is
//! always the same.

use super::VmInstance;
use crate::jailer::chown_to;
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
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
        replace(&node.path, &own, |new| {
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
        self.0
            .as_ref()
            .map_or(Ok(()), |node| take_away(&node.path, &own))
    }

    /// As [`remove`](Self::remove), in a jail whose VM isn't known here.
    pub fn remove_in(chroot_root: &Path) -> Result<()> {
        take_away(&chroot_root.join(INSIDE), &own)
    }
}

/// How the owner of a node is changed; the tests can't.
type Own<'a> = &'a dyn Fn(&File, u32) -> Result<()>;

fn take_away(path: &Path, own: Own) -> Result<()> {
    unlink(&unfinished(path), own)?;
    unlink(path, own)
}

fn unlink(path: &Path, own: Own) -> Result<()> {
    disowned(path, own, || {
        super::jailed::remove_if_there(path).context("the jail's data drive")
    })
}

/// Make `uid` the owner of what `file` is open on.
fn own(file: &File, uid: u32) -> Result<()> {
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

/// `fchmod` refuses a path descriptor; its link in `/proc` leads to the file itself.
fn set_mode(file: &File, mode: u32) -> Result<()> {
    let itself = format!("/proc/self/fd/{}", file.as_raw_fd());
    std::fs::set_permissions(itself, PermissionsExt::from_mode(mode))
        .context("change a node's mode")
}

/// Do `act`, which takes the node at `path` from there, once nobody but root can open that node. Its
/// name isn't all that leads to it: a VMM that kept a hard link or a path descriptor would open it again
/// by that, and as its owner may have let everybody. If `act` fails, the node is as before.
///
/// **The owner first, then the mode:** only the owner can change the mode, so from the first step on it
/// stays what the second makes it. A mode of 0 shuts an ACL's entries too, as it is their mask.
///
/// This stops opens to come. What the VMM has open already it keeps; that is a user of the device itself,
/// whose number can't become another's before it closes.
fn disowned(path: &Path, own: Own, act: impl FnOnce() -> Result<()>) -> Result<()> {
    // A path descriptor: nothing opens the device.
    let old = File::options()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path);
    let old = match old {
        Err(e) if e.kind() == ErrorKind::NotFound => return act(),
        old => old.with_context(|| format!("look at {}", path.display()))?,
    };
    let was = old.metadata()?;
    own(&old, 0)
        .and_then(|()| set_mode(&old, 0))
        .and_then(|()| act())
        .inspect_err(|_| {
            let _ = set_mode(&old, was.mode() & 0o7777);
            let _ = own(&old, was.uid());
        })
}

/// Where the next node is made: in the VMM's sight, and its own just before it takes `path`'s place.
fn unfinished(path: &Path) -> PathBuf {
    path.with_extension("new")
}

/// Put what `make` makes in the place of `path`, whole or not at all.
fn replace(path: &Path, own: Own, make: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let new = unfinished(path);
    // A server that died here left it.
    unlink(&new, own)?;
    make(&new)
        .and_then(|()| {
            disowned(path, own, || {
                std::fs::rename(&new, path).with_context(|| format!("replace {}", path.display()))
            })
        })
        .map_err(|e| match unlink(&new, own) {
            Ok(()) => e,
            // Its name stays, for the next try to take it away.
            Err(left) => e.context(format!("and the new node is left: {left:#}")),
        })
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
        let own = |f: &File, uid| {
            let there =
                std::fs::metadata(&path).is_ok_and(|m| m.ino() == f.metadata().unwrap().ino());
            said.borrow_mut().push((uid, there));
            Ok(())
        };
        let make = |p: &Path| Ok(std::fs::write(p, "b")?);
        replace(&path, &own, make).unwrap();
        assert_eq!(said.take(), [(0, true)]);
        assert!(disowned(&path, &own, || anyhow::bail!("rename")).is_err());
        assert_eq!(said.take(), [(0, true), (me, true)]);
        // One that can't be taken away keeps its name, and nothing takes its place.
        let refused = |_: &File, _| anyhow::bail!("chown");
        assert!(replace(&path, &refused, |p| Ok(std::fs::write(p, "c")?)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "b");
        disowned(&path, &own, || Ok(std::fs::remove_file(&path)?)).unwrap();
        assert_eq!(said.take(), [(0, true)]);
        // Nothing there is nothing to take.
        disowned(&path, &own, || Ok(())).unwrap();
        assert!(said.take().is_empty());
    }

    /// A VMM that let everybody open its node, and kept a link to it, can't open that any more: the mode
    /// goes too, after the owner, who could set it again. Both are back if the node stays.
    #[test]
    fn a_kept_link_opens_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let [path, new, kept] = ["data", "data.new", "kept"].map(|n| dir.path().join(n));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().mode() & 0o7777;
        let open_to_all = |p: &Path| {
            let _ = std::fs::remove_file(&kept);
            std::fs::write(p, "a").unwrap();
            std::fs::set_permissions(p, PermissionsExt::from_mode(0o666)).unwrap();
            std::fs::hard_link(p, &kept).unwrap();
        };
        // Only root can give a file away, so here it stays ours: the mode alone shuts it.
        let at = std::cell::RefCell::new(Vec::new());
        let own = |f: &File, _| {
            at.borrow_mut().push(f.metadata()?.mode() & 0o7777);
            Ok(())
        };
        let shut = |what| {
            assert_eq!(mode(&kept), 0, "{what}");
            // SAFETY: it only asks.
            if unsafe { libc::geteuid() } != 0 {
                assert!(File::open(&kept).is_err(), "{what}");
            }
            assert_eq!(at.take(), [0o666], "{what}: the owner first");
        };
        open_to_all(&path);
        replace(&path, &own, |p| Ok(std::fs::write(p, "b")?)).unwrap();
        shut("replaced");
        assert_ne!(mode(&path), 0);
        std::fs::remove_file(&path).unwrap();
        open_to_all(&path);
        take_away(&path, &own).unwrap();
        shut("taken away");
        // What a server that died before the rename left.
        open_to_all(&new);
        take_away(&path, &own).unwrap();
        shut("unfinished");
        open_to_all(&new);
        replace(&path, &own, |p| Ok(std::fs::write(p, "b")?)).unwrap();
        shut("unfinished, at the next");
        assert!(!new.exists());
        // One whose making fails halfway.
        let fails = |p: &Path| {
            open_to_all(p);
            anyhow::bail!("chown")
        };
        assert!(replace(&path, &own, fails).is_err());
        shut("failed");
        open_to_all(&path);
        assert!(disowned(&path, &own, || anyhow::bail!("rename")).is_err());
        assert_eq!(mode(&path), 0o666);
    }

    #[test]
    fn a_jail_without_a_node_has_nothing_removed() {
        let dir = tempfile::tempdir().unwrap();
        DataDrive::default().remove().unwrap();
        DataDrive::jailed(dir.path(), 200_002).remove().unwrap();
        DataDrive::remove_in(dir.path()).unwrap();
    }

    /// Whether a process of `uid` can open `path`. For this thread alone, which then ends.
    fn opens_as(uid: u32, path: &Path) -> bool {
        let path = path.to_path_buf();
        let opens = std::thread::spawn(move || {
            // SAFETY: no memory is involved. Root's say over files goes with the user.
            unsafe {
                libc::setfsgid(uid);
                libc::setfsuid(uid);
            }
            File::open(path).is_ok()
        });
        opens.join().unwrap()
    }

    #[test]
    #[ignore = "needs root: mknod and a block device"]
    fn a_jailed_vms_path_leads_to_the_device_named_last() {
        let sh = |c: &str| {
            let out = std::process::Command::new("sh").args(["-c", c]).output();
            String::from_utf8(out.unwrap().stdout).unwrap()
        };
        // Not in /tmp, which may be mounted `nodev`; and the VMM is to get as far as the node.
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let open_to_all = |p: &Path, mode| {
            std::fs::set_permissions(p, PermissionsExt::from_mode(mode)).unwrap();
        };
        open_to_all(dir.path(), 0o755);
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
            if linked {
                open_to_all(&kept, 0o666);
            }
            let seen = drive.seen_as(dev);
            let opens = linked && opens_as(200_002, &kept);
            let (want, got) = (std::fs::metadata(dev), std::fs::metadata(&node));
            sh(&format!("losetup -d {}", dev.display()));
            assert_eq!(seen.unwrap(), Path::new(INSIDE));
            assert!(!opens, "a kept link opens");
            let got = got.unwrap();
            assert_eq!(got.rdev(), want.unwrap().rdev());
            assert_eq!((got.uid(), got.mode() & 0o777), (200_002, 0o600));
        }
        assert!(drive.seen_as(&dir.path().join("1")).is_err(), "a file");
        std::fs::remove_file(&kept).unwrap();
        std::fs::hard_link(&node, &kept).unwrap();
        open_to_all(&kept, 0o666);
        // `/dev/null`'s number, as the loop is gone: that the user gets as far as an open at all.
        let null = dir.path().join("null");
        sh(&format!("mknod -m 666 {} c 1 3", null.display()));
        assert!(opens_as(200_002, &null));
        drive.remove().unwrap();
        assert!(!node.exists());
        let kept = std::fs::metadata(&kept).unwrap();
        assert_eq!((kept.uid(), kept.mode() & 0o7777), (0, 0));
    }
}

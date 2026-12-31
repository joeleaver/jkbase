use super::*;
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;

/// A chroot as a VM leaves it, with the originals of its files outside.
struct Left {
    tmp: tempfile::TempDir,
    chroot: PathBuf,
}

const FILES: [(&str, u32); 6] = [
    ("drives/metadata", 0o440),
    ("drives/layer0", 0o444),
    ("snap/from.snapshot", 0o440),
    ("snap/from.mem", 0o440),
    ("snap/to.snapshot", 0o660),
    ("snap/to.mem", 0o660),
];

impl Left {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let chroot = std::fs::canonicalize(tmp.path()).unwrap().join("fc/shop");
        for d in ["drives", "snap/ram", "run"] {
            std::fs::create_dir_all(chroot.join("root").join(d)).unwrap();
        }
        let left = Self { tmp, chroot };
        for (inside, mode) in FILES {
            let out = left.outside(inside);
            std::fs::write(&out, inside).unwrap();
            std::fs::set_permissions(&out, PermissionsExt::from_mode(mode)).unwrap();
            std::fs::hard_link(&out, left.chroot.join("root").join(inside)).unwrap();
        }
        left
    }

    fn outside(&self, inside: &str) -> PathBuf {
        self.tmp.path().join(inside.replace('/', "-"))
    }

    fn mode(&self, inside: &str) -> u32 {
        std::fs::metadata(self.outside(inside)).unwrap().mode() & 0o7777
    }
}

/// Clears it as if `mounts` were there, and tells whose files were given back and what was unmounted.
/// With `stuck` an unmount changes nothing.
fn clear_with(dir: &Path, mounts: &[PathBuf], stuck: bool) -> (Result<()>, usize, Vec<PathBuf>) {
    let there = RefCell::new(mounts.to_vec());
    let (given, unmounted) = (RefCell::new(0), RefCell::new(Vec::new()));
    let r = clear_by(
        dir,
        &Acts {
            chown: &|f, uid, gid| {
                assert_eq!((uid, gid), (0, 0));
                assert_eq!(f.metadata()?.mode() & 0o777, 0o600, "closed first");
                *given.borrow_mut() += 1;
                Ok(())
            },
            own: &|_, _| Ok(()),
            // Only root can give a file another gid.
            given: &|m| m.mode() & 0o004 == 0,
            mountinfo: &|| {
                let line = |m: &PathBuf| format!("9 1 0:9 / {} rw - tmpfs t rw\n", m.display());
                Ok(there.borrow().iter().map(line).collect::<String>().into())
            },
            unmount: &|at| {
                unmounted.borrow_mut().push(at.to_path_buf());
                if !stuck {
                    let last = there.borrow_mut().pop();
                    assert_eq!(last.as_deref(), Some(at));
                }
                Ok(())
            },
        },
    );
    (r, given.into_inner(), unmounted.into_inner())
}

#[test]
fn a_vms_own_files_are_roots_again_and_the_shared_ones_stay() {
    let left = Left::new();
    let (r, given, unmounted) = clear_with(&left.chroot, &[], false);
    r.unwrap();
    assert_eq!((given, unmounted.len()), (5, 0));
    for (inside, _) in FILES {
        let want = if inside == "drives/layer0" {
            0o444
        } else {
            0o600
        };
        assert_eq!(left.mode(inside), want, "{inside}");
        assert_eq!(
            std::fs::read_to_string(left.outside(inside)).unwrap(),
            inside
        );
    }
    assert!(!left.chroot.exists());
    clear_with(&left.chroot, &[], false).0.expect("none left");
}

/// P0-JAIL-CLEAR: a removal through a live mount would empty what is mounted.
#[test]
fn nothing_is_removed_while_something_is_mounted() {
    let left = Left::new();
    let ram = left.chroot.join("root/snap/ram");
    let (r, _, tried) = clear_with(&left.chroot, std::slice::from_ref(&ram), true);
    assert!(format!("{:#}", r.unwrap_err()).contains("still mounted"));
    assert_eq!(tried, std::slice::from_ref(&ram));
    assert!(ram.exists() && left.chroot.join("root/drives/layer0").exists());
    // Not even the next time, until it is gone; one of another VM is in nobody's way.
    let other = left.chroot.with_file_name("shop2").join("root/snap/ram");
    let mounts = [other, ram.clone(), ram.clone()];
    let there = RefCell::new(mounts.to_vec());
    let failing = Acts {
        chown: &|_, _, _| Ok(()),
        own: &|_, _| Ok(()),
        given: &|_| false,
        mountinfo: &|| {
            let line = |m: &PathBuf| format!("9 1 0:9 / {} rw - tmpfs t rw\n", m.display());
            Ok(there.borrow().iter().map(line).collect::<String>().into())
        },
        unmount: &|_| Err(std::io::Error::from_raw_os_error(libc::EBUSY)),
    };
    assert!(clear_by(&left.chroot, &failing).is_err());
    assert!(ram.exists());
    // One over the other, as after a server that died.
    let (r, _, unmounted) = clear_with(&left.chroot, &mounts[1..], false);
    r.unwrap();
    assert_eq!(unmounted, [ram.clone(), ram]);
    assert!(!left.chroot.exists());
}

#[test]
fn no_link_in_a_chroot_is_followed() {
    use std::os::unix::fs::symlink;
    let left = Left::new();
    let root = left.chroot.join("root");
    let victim = left.tmp.path().join("victim");
    std::fs::create_dir(&victim).unwrap();
    for name in ["from.mem", "to.mem", "metadata", "data"] {
        std::fs::write(victim.join(name), "another VM's").unwrap();
        std::fs::set_permissions(victim.join(name), PermissionsExt::from_mode(0o640)).unwrap();
    }
    std::fs::remove_file(root.join("snap/from.mem")).unwrap();
    symlink(victim.join("from.mem"), root.join("snap/from.mem")).unwrap();
    std::fs::remove_dir_all(root.join("drives")).unwrap();
    symlink(&victim, root.join("drives")).unwrap();
    let (r, given, _) = clear_with(&left.chroot, &[], false);
    r.unwrap();
    assert_eq!(given, 3, "the snapshots' files that are there");
    assert!(!left.chroot.exists());
    for name in ["from.mem", "to.mem", "metadata", "data"] {
        let mode = std::fs::metadata(victim.join(name)).unwrap().mode();
        assert_eq!(mode & 0o777, 0o640, "{name}");
    }
}

#[test]
fn mounts_are_told_by_whole_names_as_the_kernel_writes_them() {
    let info = b"\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw\n\
40 22 0:50 / /d/a\\040b/shop/root/snap/ram rw,nosuid - tmpfs tmpfs rw\n\
41 22 0:51 / /d/a\\040b/shop2/root/snap/ram rw,nosuid - tmpfs tmpfs rw\n\
42 22 0:52 / /d/a\\040b/shop rw - tmpfs tmpfs rw\n\
43 22 0:53 / /d/x\\134\\9 rw - tmpfs tmpfs rw\n";
    let of = |dir: &str| mounts_in(info, Path::new(dir));
    let want = ["/d/a b/shop/root/snap/ram", "/d/a b/shop"].map(PathBuf::from);
    assert_eq!(of("/d/a b/shop"), want);
    assert_eq!(of("/d/x\\\\9").len(), 1);
    assert!(of("/e").is_empty());
}

use super::*;
use std::cell::RefCell;

#[test]
fn only_roots_own_file_is_opened_to_all() {
    const VMM: u32 = 210_002;
    let open = |owner, mode: u32| opened_to_all(owner, 0o100_000 | mode, VMM).ok();
    assert_eq!(open(0, 0o444), Some(false));
    assert_eq!(open(1000, 0o644), Some(false));
    for mode in [0o400, 0o440, 0o600, 0o000] {
        assert_eq!(open(0, mode), Some(true), "{mode:o}");
        assert_eq!(open(1000, mode), None, "{mode:o}");
    }
    for mode in [0o620, 0o602, 0o666] {
        assert_eq!(open(0, mode), None, "{mode:o}");
    }
    assert_eq!(open(VMM, 0o444), None);
}

/// Closed while it changes its gid, and in the chroot by then, where a reap finds it.
#[test]
fn a_private_file_is_never_open_to_the_gid_it_had() {
    let dir = tempfile::tempdir().unwrap();
    let (src, to) = (dir.path().join("mem"), dir.path().join("jail/snap/mem"));
    std::fs::write(&src, "x").unwrap();
    std::fs::set_permissions(&src, PermissionsExt::from_mode(0o660)).unwrap();
    let seen = RefCell::new(Vec::new());
    let chown = |f: &File, uid, gid| {
        let linked = std::fs::metadata(&to)?.ino() == f.metadata()?.ino();
        let mode = f.metadata()?.mode() & 0o777;
        seen.borrow_mut().push((uid, gid, mode, linked));
        Ok(())
    };
    open_to_gid(&src, &to, 7, 0o440, &chown).unwrap();
    assert_eq!(seen.take(), [(0, 7, 0o600, true)]);
    assert_eq!(std::fs::metadata(&src).unwrap().mode() & 0o777, 0o440);
    // One whose gid can't be set stays closed.
    std::fs::remove_file(&to).unwrap();
    let refused = |_: &File, _, _| anyhow::bail!("chown");
    assert!(open_to_gid(&src, &to, 7, 0o440, &refused).is_err());
    assert_eq!(std::fs::metadata(&src).unwrap().mode() & 0o777, 0o600);
    // What a link leads to isn't it.
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&src, &link).unwrap();
    assert!(open_to_gid(&link, &to.with_file_name("other"), 7, 0o440, &chown).is_err());
    assert!(open_to_gid(&dir.path().join("none"), &to, 7, 0o440, &chown).is_err());
    assert!(seen.take().is_empty());
}

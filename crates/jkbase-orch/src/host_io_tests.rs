use super::*;

/// A plain directory stands in for the cgroup parent. cgroupfs creates `cgroup.procs` with
/// each dir; a plain fs needs it made by hand (the child opens it without O_CREAT, as it must
/// on cgroupfs), and the leaf then can't be rmdir'd: tests remove it with the tempdir.
fn fake_group(parent: &Path, id: &str) -> BuildIo {
    let io = BuildIo::under(Some(parent), id).unwrap();
    std::fs::write(io.leaf().unwrap().join("cgroup.procs"), "").unwrap();
    io
}

/// The child must write `0` into its leaf's `cgroup.procs` before exec (in cgroupfs that
/// write moves the writer).
#[test]
fn the_child_writes_itself_into_its_builds_leaf_before_exec() {
    let dir = tempfile::tempdir().unwrap();
    let io = fake_group(dir.path(), "b1-s-web");
    let out = io.command("true").unwrap().output().unwrap();
    assert!(out.status.success());
    let leaf = io.leaf().unwrap();
    assert_eq!(
        std::fs::read_to_string(leaf.join("cgroup.procs")).unwrap(),
        "0"
    );
}

/// The fix for the shared-FIFO blocker: two builds' helpers never share a leaf, and every
/// leaf is a DIRECT child of the capped parent (blk-throttle round-robins only between those).
#[test]
fn each_build_gets_its_own_leaf_directly_under_the_parent() {
    let dir = tempfile::tempdir().unwrap();
    let a = BuildIo::under(Some(dir.path()), "b1-s-web").unwrap();
    let b = BuildIo::under(Some(dir.path()), "b2-s-web").unwrap();
    // The same id twice (two targets whose names truncate alike) still gets two leaves.
    let a2 = BuildIo::under(Some(dir.path()), "b1-s-web").unwrap();
    let leaves = [a.leaf().unwrap(), b.leaf().unwrap(), a2.leaf().unwrap()];
    for leaf in leaves {
        assert!(leaf.is_dir());
        assert_eq!(leaf.parent(), Some(dir.path()));
        let name = leaf.file_name().unwrap().to_str().unwrap();
        assert!(is_host_leaf(name), "{name}");
        assert!(
            crate::jailer::sanitize_id(name).unwrap() != name,
            "never a build VM id"
        );
    }
    assert_ne!(leaves[0], leaves[1]);
    assert_ne!(leaves[0], leaves[2]);
}

/// The leaf goes when the last clone drops, not before: no cgroup leaks per build.
#[test]
fn the_leaf_is_removed_when_the_last_clone_drops() {
    let dir = tempfile::tempdir().unwrap();
    let io = BuildIo::under(Some(dir.path()), "b3-f-fn").unwrap();
    let leaf = io.leaf().unwrap().to_path_buf();
    let clone = io.clone();
    drop(io);
    assert!(leaf.is_dir(), "a clone still holds the group");
    drop(clone);
    assert!(!leaf.exists());
}

/// The off-thread retry only waits out EBUSY (a straggler still exiting): any other refusal
/// leaves the leaf for the reaper at once, loudly. (The EBUSY wait itself needs cgroupfs.)
#[test]
fn a_leaf_that_is_not_just_busy_is_left_for_the_reaper() {
    let dir = tempfile::tempdir().unwrap();
    let leaf = dir.path().join("_host-x-0");
    std::fs::create_dir(&leaf).unwrap();
    std::fs::write(leaf.join("straggler"), "").unwrap();
    let started = Instant::now();
    remove_when_idle(&leaf); // ENOTEMPTY, not EBUSY
    assert!(started.elapsed() < REMOVE_WAIT / 2, "gave up at once");
    assert!(leaf.exists());
}

/// Fail-closed: a child that cannot join its leaf never runs.
#[test]
fn a_child_that_cannot_join_does_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let io = BuildIo::under(Some(dir.path()), "b4-s-x").unwrap();
    // `cgroup.procs` is a directory, so the child's open(O_WRONLY) fails.
    std::fs::create_dir(io.leaf().unwrap().join("cgroup.procs")).unwrap();
    let marker = dir.path().join("ran");
    let err = io
        .command("touch")
        .unwrap()
        .arg(&marker)
        .status()
        .expect_err("the spawn must fail");
    assert_eq!(err.raw_os_error(), Some(libc::EISDIR));
    assert!(!marker.exists(), "the program must not have run");
}

/// A reaped (vanished) leaf is not recreated behind its build's back: the spawn fails.
#[test]
fn a_vanished_leaf_fails_the_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let io = BuildIo::under(Some(dir.path()), "b5-s-x").unwrap();
    std::fs::remove_dir(io.leaf().unwrap()).unwrap();
    assert!(io.command("true").unwrap().status().is_err());
    assert!(!io.leaf().unwrap().exists());
}

#[test]
fn ids_that_are_not_build_vm_ids_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    for bad in ["", "a/b", "../x", "a_b", "a.b"] {
        assert!(BuildIo::under(Some(dir.path()), bad).is_err(), "{bad:?}");
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn unplaced_is_a_plain_command() {
    let io = BuildIo::under(None, "b6-s-x").unwrap();
    assert!(io.leaf().is_none());
    assert!(io.command("true").unwrap().status().unwrap().success());
}

#[test]
fn a_service_child_never_touches_the_build_leaf() {
    // A leaf no child can join: Build must refuse to run, Service must run regardless,
    // so a wake never depends on (or queues behind) the build cgroup.
    let dir = tempfile::tempdir().unwrap();
    let io = BuildIo::under(Some(dir.path()), "b7-s-x").unwrap();
    std::fs::create_dir(io.leaf().unwrap().join("cgroup.procs")).unwrap();
    let mut service = command_as(IoClass::Service, "true").unwrap();
    assert!(service.status().unwrap().success());
    let mut build = command_as(IoClass::Build(&io), "true").unwrap();
    assert!(
        build.status().is_err(),
        "a build child that cannot join must not run"
    );
}

#[tokio::test]
async fn the_tokio_variant_joins_too() {
    let dir = tempfile::tempdir().unwrap();
    let io = fake_group(dir.path(), "b8-s-x");
    let status = io.tokio_command("true").unwrap().status().await.unwrap();
    assert!(status.success());
    let leaf = io.leaf().unwrap();
    assert_eq!(
        std::fs::read_to_string(leaf.join("cgroup.procs")).unwrap(),
        "0"
    );
}

/// On-box, against real cgroupfs, as root: `JKB_CGROUP_PARENT=/sys/fs/cgroup/<scratch> <testbin>
/// --ignored onbox_`. Creates (and removes) per-build leaves under that existing cgroup; two
/// builds' helpers must land in different leaves, each a direct child of it, and the leaves
/// must go with the builds. Skips without the variable.
#[test]
#[ignore]
fn onbox_two_builds_helpers_land_in_their_own_leaves() {
    let Some(parent) = std::env::var_os("JKB_CGROUP_PARENT").map(PathBuf::from) else {
        eprintln!("skipping: set JKB_CGROUP_PARENT to an existing cgroup-v2 dir");
        return;
    };
    let rel = parent
        .strip_prefix("/sys/fs/cgroup")
        .expect("a cgroup under /sys/fs/cgroup");
    let cgroup_of = |io: &BuildIo| {
        let out = io
            .command("cat")
            .unwrap()
            .arg("/proc/self/cgroup")
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let a = BuildIo::under(Some(&parent), "b1-s-onbox").unwrap();
    let b = BuildIo::under(Some(&parent), "b2-s-onbox").unwrap();
    let (in_a, in_b) = (cgroup_of(&a), cgroup_of(&b));
    eprintln!("{in_a}\n{in_b}");
    assert_ne!(in_a, in_b);
    for (io, got) in [(&a, &in_a), (&b, &in_b)] {
        let name = io.leaf().unwrap().file_name().unwrap().to_str().unwrap();
        assert_eq!(*got, format!("0::/{}/{name}", rel.display()));
    }
    let leaves = [
        a.leaf().unwrap().to_path_buf(),
        b.leaf().unwrap().to_path_buf(),
    ];
    drop((a, b));
    assert!(
        leaves.iter().all(|l| !l.exists()),
        "no cgroup leaks per build"
    );
}

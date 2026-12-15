//! Host-side bulk I/O done *for* a build runs in the build cgroup, not the service's.
//!
//! A build's disk traffic is not only its VM's: the host formats its drives (`fallocate` +
//! `mkfs.ext4`), packs the tenant's source into an image (`mkfs.ext4 -d`), copies its compile
//! cache (`cp`), dumps its output (`debugfs`) and precompiles its functions. Their volume is
//! tenant-sized. Left in `jkbase.service`'s cgroup they would compete for the disk at the
//! SERVICE's weight — the same as tenant VMs — so a build could still starve tenants' reads
//! through the host. Each such child is moved, before it execs, into a leaf of the build cgroup
//! parent (`jkbase-build/_host`), so its I/O is charged to the low build weight
//! (`docs/build-io-priority-design.md`).
//!
//! The leaf is also where page-cache ownership starts: an image `mkfs` dirtied first is
//! written back through the dirtier's cgroup until the kernel switches the inode, so creating
//! build images from the build cgroup keeps the VM's later writes on the build weight from
//! the first byte.
//!
//! Lifecycle: the leaf lives under the build parent, so the build reaper (boot + shutdown)
//! kills a child left mid-run exactly as it kills an orphaned build VM. That replaces the
//! service cgroup's kill-on-stop these children had before.
//!
//! Only work done *for a build* belongs there. A helper the tenant-facing paths share (a wake
//! reading a project's metadata image, the baselayers GC, a DB VM's metadata image) takes an
//! [`IoClass`] from its caller and runs [`IoClass::Service`] as a plain child of the service:
//! a wake must never queue behind a hostile build's I/O budget, nor fail because the build
//! leaf was being reaped.
//!
//! Unconfigured (tests, dev runs without a provisioned build cgroup, the smoke examples) the
//! helpers return plain commands. Configured, placement is fail-closed: a child that could not
//! join the leaf does not run at the service's priority, the spawn fails instead.

use std::ffi::{CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};

/// The leaf, set once at startup by the server after it provisioned the build cgroup.
static BUILD_IO_LEAF: OnceLock<PathBuf> = OnceLock::new();

/// Name of the host-work leaf under the build cgroup parent. Build VM ids are
/// `[A-Za-z0-9-]` ([`crate::jailer::sanitize_id`]), so `_` can never collide with one.
pub const HOST_LEAF: &str = "_host";

/// Route every later [`command`] / [`tokio_command`] child into `leaf` (a cgroup-v2 dir).
/// First call wins; returns false if a different leaf was already configured.
pub fn set_build_io_cgroup(leaf: PathBuf) -> bool {
    BUILD_IO_LEAF.get_or_init(|| leaf.clone()) == &leaf
}

/// Whose disk I/O a helper's child is: the caller decides, since some helpers serve both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoClass {
    /// Work done for a build: joins the build I/O cgroup ([`command`]).
    Build,
    /// Work on a tenant-facing path (wake, GC, a runtime VM's metadata): a plain child, at the
    /// service's weight.
    Service,
}

/// A `std` command for `program`, placed by `class`.
pub fn command_as(class: IoClass, program: impl AsRef<OsStr>) -> Result<std::process::Command> {
    command_as_in(class, program, build_io_cgroup())
}

fn command_as_in(
    class: IoClass,
    program: impl AsRef<OsStr>,
    leaf: Option<&Path>,
) -> Result<std::process::Command> {
    match class {
        IoClass::Build => command_in(program, leaf),
        IoClass::Service => Ok(std::process::Command::new(program)),
    }
}

/// The configured leaf, if any.
pub fn build_io_cgroup() -> Option<&'static Path> {
    BUILD_IO_LEAF.get().map(PathBuf::as_path)
}

/// A `std` command for `program` that joins the build I/O cgroup before exec.
pub fn command(program: impl AsRef<OsStr>) -> Result<std::process::Command> {
    command_in(program, build_io_cgroup())
}

/// A `tokio` command for `program` that joins the build I/O cgroup before exec.
pub fn tokio_command(program: impl AsRef<OsStr>) -> Result<tokio::process::Command> {
    tokio_command_in(program, build_io_cgroup())
}

/// [`tokio_command`] against an explicit leaf (`None` = a plain command).
pub fn tokio_command_in(
    program: impl AsRef<OsStr>,
    leaf: Option<&Path>,
) -> Result<tokio::process::Command> {
    let mut cmd = tokio::process::Command::new(program);
    if let Some(procs) = prepare(leaf)? {
        // SAFETY: see `join_cgroup`; the closure only makes async-signal-safe syscalls and
        // allocates nothing (the path was turned into a C string before the fork).
        unsafe {
            cmd.pre_exec(move || join_cgroup(&procs));
        }
    }
    Ok(cmd)
}

/// [`command`] against an explicit leaf (`None` = a plain command).
pub fn command_in(
    program: impl AsRef<OsStr>,
    leaf: Option<&Path>,
) -> Result<std::process::Command> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(program);
    if let Some(procs) = prepare(leaf)? {
        // SAFETY: as in `tokio_command`.
        unsafe {
            cmd.pre_exec(move || join_cgroup(&procs));
        }
    }
    Ok(cmd)
}

/// Make sure the leaf exists (the reaper removes it with the build leaves) and return its
/// `cgroup.procs` as a C string, ready for the child.
fn prepare(leaf: Option<&Path>) -> Result<Option<CString>> {
    let Some(leaf) = leaf else {
        return Ok(None);
    };
    std::fs::create_dir_all(leaf)
        .with_context(|| format!("create build I/O cgroup {}", leaf.display()))?;
    let procs = leaf.join("cgroup.procs");
    let c = CString::new(procs.as_os_str().as_bytes())
        .with_context(|| format!("NUL in cgroup path {}", procs.display()))?;
    Ok(Some(c))
}

/// In the forked child: move this process into the cgroup (`0` = the writer itself). Uses
/// only `open`/`write`/`close`, which are async-signal-safe, so it is sound after a fork
/// from the multithreaded server.
fn join_cgroup(procs: &CString) -> std::io::Result<()> {
    // SAFETY: `procs` is a valid NUL-terminated path; the fd is closed on every path.
    unsafe {
        let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let n = libc::write(fd, b"0".as_ptr().cast(), 1);
        let err = std::io::Error::last_os_error();
        libc::close(fd);
        if n != 1 {
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain directory stands in for the cgroup: the child must write `0` into its
    /// `cgroup.procs` before exec (in cgroupfs that write moves the writer).
    #[test]
    fn the_child_writes_itself_into_the_leaf_before_exec() {
        let dir = tempfile::tempdir().unwrap();
        let leaf = fake_leaf(dir.path());
        let out = command_in("true", Some(&leaf)).unwrap().output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            std::fs::read_to_string(leaf.join("cgroup.procs")).unwrap(),
            "0"
        );
    }

    /// A fake cgroup leaf: cgroupfs creates `cgroup.procs` with the dir; a plain fs needs it
    /// made by hand (the child opens it without O_CREAT, as it must on cgroupfs).
    fn fake_leaf(root: &Path) -> PathBuf {
        let leaf = root.join("jkbase-build").join(HOST_LEAF);
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::write(leaf.join("cgroup.procs"), "").unwrap();
        leaf
    }

    /// The reaper removes the leaf with the build leaves; the next spawn recreates it.
    #[test]
    fn a_removed_leaf_is_recreated_before_the_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let leaf = dir.path().join("jkbase-build").join(HOST_LEAF);
        let procs = prepare(Some(&leaf)).unwrap().unwrap();
        assert!(leaf.is_dir());
        assert_eq!(
            procs.as_bytes(),
            leaf.join("cgroup.procs").as_os_str().as_bytes()
        );
    }

    /// Fail-closed: a child that cannot join the leaf never runs.
    #[test]
    fn a_child_that_cannot_join_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let leaf = dir.path().join("leaf");
        // `cgroup.procs` is a directory, so the child's open(O_WRONLY) fails.
        std::fs::create_dir_all(leaf.join("cgroup.procs")).unwrap();
        let marker = dir.path().join("ran");
        let err = command_in("touch", Some(&leaf))
            .unwrap()
            .arg(&marker)
            .status()
            .expect_err("the spawn must fail");
        assert_eq!(err.raw_os_error(), Some(libc::EISDIR));
        assert!(!marker.exists(), "the program must not have run");
    }

    #[test]
    fn unconfigured_is_a_plain_command() {
        let out = command_in("true", None).unwrap().output().unwrap();
        assert!(out.status.success());
    }

    #[test]
    fn a_service_child_never_touches_the_build_leaf() {
        // A leaf no child can join: Build must refuse to run, Service must run regardless,
        // so a wake never depends on (or queues behind) the build cgroup.
        let dir = tempfile::tempdir().unwrap();
        let leaf = dir.path().join("leaf");
        std::fs::create_dir_all(leaf.join("cgroup.procs")).unwrap();
        let mut service = command_as_in(IoClass::Service, "true", Some(&leaf)).unwrap();
        assert!(service.status().unwrap().success());
        let mut build = command_as_in(IoClass::Build, "true", Some(&leaf)).unwrap();
        assert!(build.status().is_err(), "a build child that cannot join must not run");
    }

    #[tokio::test]
    async fn the_tokio_variant_joins_too() {
        let dir = tempfile::tempdir().unwrap();
        let leaf = fake_leaf(dir.path());
        let status = tokio_command_in("true", Some(&leaf))
            .unwrap()
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(leaf.join("cgroup.procs")).unwrap(),
            "0"
        );
    }
}

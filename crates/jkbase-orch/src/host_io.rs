//! Host-side bulk I/O done *for* a build runs in the build cgroup, not the service's.
//!
//! A build's disk traffic is not only its VM's: the host formats its drives (`fallocate` +
//! `mkfs.ext4`), packs the tenant's source into an image (`mkfs.ext4 -d`), copies its compile
//! cache (`cp`), dumps its output (`debugfs`) and precompiles its functions. Their volume is
//! tenant-sized. Left in `jkbase.service`'s cgroup they would compete for the disk at the
//! SERVICE's priority — the same as tenant VMs — so a build could still starve tenants' reads
//! through the host. Each such child is moved, before it execs, into a leaf of the build cgroup
//! parent, so its I/O is held to the build cap (`docs/build-io-priority-design.md`).
//!
//! One leaf PER BUILD ([`BuildIo`]: `<build parent>/_host-<id>-<n>`), a direct child of the
//! capped parent, beside the build VMs' own leaves. blk-throttle queues an over-cap bio at the
//! capped ancestor, in a FIFO per DIRECT child the bio came up through, and serves those
//! children round-robin. So builds' helpers must be siblings: one shared leaf (or a shared
//! uncapped `_host` with per-build children under it — the bios still queue in `_host`'s one
//! FIFO at the parent; measured, 3.8 s vs 25 ms) would put build B's `mkfs` behind the
//! gigabytes of build A's cache `cp`, draining at a fraction of the cap.
//!
//! The leaf is also where page-cache ownership starts: an image `mkfs` dirtied first is
//! written back through the dirtier's cgroup until the kernel switches the inode, so creating
//! build images from the build cgroup keeps the VM's later writes on the build cap from
//! the first byte.
//!
//! Lifecycle: a [`BuildIo`] creates its leaf and removes it when its last clone drops (the
//! build's helpers are done). A leaf left behind (a crash, a straggler outliving the retry) is
//! under the build parent, so the build reaper (boot + shutdown) kills and removes it exactly
//! as it does an orphaned build VM's.
//!
//! Only work done *for a build* belongs there. A helper the tenant-facing paths share (a wake
//! reading a project's metadata image, the baselayers GC, a DB VM's metadata image) takes an
//! [`IoClass`] from its caller and runs [`IoClass::Service`] as a plain child of the service:
//! a wake must never queue behind a hostile build's I/O budget, nor fail because a build leaf
//! was being reaped.
//!
//! Unconfigured (tests, dev runs without a provisioned build cgroup, SSD hosts, the smoke
//! examples) a [`BuildIo`] is unplaced and its commands are plain. Configured, placement is
//! fail-closed: a child that could not join its leaf does not run at the service's priority,
//! the spawn fails instead.

use std::ffi::{CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::warn;

/// The capped build cgroup parent, set once at startup by the server, only while the build
/// cap is in force.
static BUILD_IO_PARENT: OnceLock<PathBuf> = OnceLock::new();
/// Makes every leaf name this process creates unique, so two builds never share a group (and
/// never remove one another's), whatever their ids.
static NEXT_GROUP: AtomicU64 = AtomicU64::new(0);

/// Prefix of a per-build host-work leaf under the build cgroup parent. Build VM ids are
/// `[A-Za-z0-9-]` ([`crate::jailer::sanitize_id`]), so `_` can never collide with one.
pub const HOST_LEAF_PREFIX: &str = "_host-";
/// How long a dropped group's leaf is retried while the kernel still holds it busy (a killed
/// `cp` being reaped). Past it, the reaper removes it at the next start or stop.
const REMOVE_WAIT: Duration = Duration::from_secs(10);
const REMOVE_POLL: Duration = Duration::from_millis(50);

/// Whether a child of the build cgroup parent is a host-work leaf (not a build VM's).
pub fn is_host_leaf(name: &str) -> bool {
    name.starts_with(HOST_LEAF_PREFIX)
}

/// Route every later [`BuildIo::for_build`] group under `parent` (a cgroup-v2 dir).
/// First call wins; returns false if a different parent was already configured.
pub fn set_build_io_parent(parent: PathBuf) -> bool {
    BUILD_IO_PARENT.get_or_init(|| parent.clone()) == &parent
}

/// The configured parent, if any.
pub fn build_io_parent() -> Option<&'static Path> {
    BUILD_IO_PARENT.get().map(PathBuf::as_path)
}

/// Whose disk I/O a helper's child is: the caller decides, since some helpers serve both.
#[derive(Clone, Copy, Debug)]
pub enum IoClass<'a> {
    /// Work done for a build: joins that build's host I/O group.
    Build(&'a BuildIo),
    /// Work on a tenant-facing path (wake, GC, a runtime VM's metadata): a plain child, at the
    /// service's priority.
    Service,
}

impl IoClass<'static> {
    /// Build I/O with no group: helpers run as plain children. For harnesses and tests that
    /// run without a provisioned build cgroup ([`BuildIo::unplaced`]).
    pub fn unplaced_build() -> Self {
        static UNPLACED: BuildIo = BuildIo { group: None };
        IoClass::Build(&UNPLACED)
    }
}

/// A `std` command for `program`, placed by `class`.
pub fn command_as(class: IoClass<'_>, program: impl AsRef<OsStr>) -> Result<std::process::Command> {
    match class {
        IoClass::Build(io) => io.command(program),
        IoClass::Service => Ok(std::process::Command::new(program)),
    }
}

/// One build's host I/O group: the cgroup leaf its host-side helpers run in. Cheap to clone;
/// the leaf is removed when the last clone drops, so hold one for as long as the build's
/// helpers run (a `spawn_blocking` closure takes its own clone).
#[derive(Clone, Debug)]
pub struct BuildIo {
    group: Option<Arc<Group>>,
}

#[derive(Debug)]
struct Group {
    leaf: PathBuf,
}

impl BuildIo {
    /// The group for build VM `id`: a fresh leaf under the configured parent, created now (a
    /// refusal fails the build, fail-closed), or an unplaced group when none is configured.
    pub fn for_build(id: &str) -> Result<Self> {
        Self::under(build_io_parent(), id)
    }

    /// [`Self::for_build`] under an explicit parent (`None` = unplaced).
    pub fn under(parent: Option<&Path>, id: &str) -> Result<Self> {
        if crate::jailer::sanitize_id(id)? != id {
            bail!("invalid build id {id:?} for a host I/O group: must be [A-Za-z0-9-]");
        }
        let Some(parent) = parent else {
            return Ok(Self::unplaced());
        };
        let n = NEXT_GROUP.fetch_add(1, Ordering::Relaxed);
        let leaf = parent.join(format!("{HOST_LEAF_PREFIX}{id}-{n}"));
        // `create_dir`, not `_all`: the name is this process's alone, and an existing dir (a
        // previous process's, the reaper failed to remove) may still hold someone's helpers.
        std::fs::create_dir(&leaf)
            .with_context(|| format!("create build host I/O cgroup {}", leaf.display()))?;
        Ok(Self {
            group: Some(Arc::new(Group { leaf })),
        })
    }

    /// No group: helpers run as plain children (tests, examples, an uncapped host).
    pub fn unplaced() -> Self {
        Self { group: None }
    }

    /// The leaf, if placed.
    pub fn leaf(&self) -> Option<&Path> {
        self.group.as_deref().map(|g| g.leaf.as_path())
    }

    /// A `std` command for `program` that joins this group before exec.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Result<std::process::Command> {
        command_in(program, self.leaf())
    }

    /// A `tokio` command for `program` that joins this group before exec.
    pub fn tokio_command(&self, program: impl AsRef<OsStr>) -> Result<tokio::process::Command> {
        tokio_command_in(program, self.leaf())
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // Every helper holding this group has returned, so the leaf is normally empty. A `cp`
        // killed on drop may still be exiting: retry off this thread, bounded.
        match std::fs::remove_dir(&self.leaf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                let leaf = std::mem::take(&mut self.leaf);
                let spawned = std::thread::Builder::new()
                    .name("build-io-rmdir".into())
                    .spawn(move || remove_when_idle(&leaf));
                if let Err(e) = spawned {
                    warn!(error = %e, "could not retry removing a build host I/O cgroup; the reaper removes it");
                }
            }
            Err(e) => {
                warn!(cgroup = %self.leaf.display(), error = %e,
                      "could not remove a build host I/O cgroup; the reaper removes it");
            }
        }
    }
}

/// Retry `rmdir` while the kernel says EBUSY, up to [`REMOVE_WAIT`].
fn remove_when_idle(leaf: &Path) {
    let deadline = Instant::now() + REMOVE_WAIT;
    loop {
        std::thread::sleep(REMOVE_POLL);
        match std::fs::remove_dir(leaf) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) && Instant::now() < deadline => {}
            Err(e) => {
                warn!(cgroup = %leaf.display(), error = %e,
                      "could not remove a build host I/O cgroup; the reaper removes it");
                return;
            }
        }
    }
}

/// A `tokio` command for `program` that joins `leaf` before exec (`None` = a plain command).
fn tokio_command_in(
    program: impl AsRef<OsStr>,
    leaf: Option<&Path>,
) -> Result<tokio::process::Command> {
    let mut cmd = tokio::process::Command::new(program);
    if let Some(procs) = procs_path(leaf)? {
        // SAFETY: see `join_cgroup`; the closure only makes async-signal-safe syscalls and
        // allocates nothing (the path was turned into a C string before the fork).
        unsafe {
            cmd.pre_exec(move || join_cgroup(&procs));
        }
    }
    Ok(cmd)
}

/// A `std` command for `program` that joins `leaf` before exec (`None` = a plain command).
fn command_in(program: impl AsRef<OsStr>, leaf: Option<&Path>) -> Result<std::process::Command> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(program);
    if let Some(procs) = procs_path(leaf)? {
        // SAFETY: as in `tokio_command_in`.
        unsafe {
            cmd.pre_exec(move || join_cgroup(&procs));
        }
    }
    Ok(cmd)
}

/// The leaf's `cgroup.procs` as a C string, ready for the child. The leaf is not created
/// here: its [`BuildIo`] made it, and one that has gone (reaped) must fail the spawn.
fn procs_path(leaf: Option<&Path>) -> Result<Option<CString>> {
    let Some(leaf) = leaf else {
        return Ok(None);
    };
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
#[path = "host_io_tests.rs"]
mod tests;

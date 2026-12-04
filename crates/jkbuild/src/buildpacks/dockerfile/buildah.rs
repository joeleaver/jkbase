//! Running `buildah` inside the build VM: one container store (its `--root`), the runtime
//! state beside it on scratch (`--runroot`), and the helpers that run a command and surface its
//! output when it fails.

use super::supervise;
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// One container store and how to reach it. `root` is on the cache drive or on scratch
/// ([`super::storage`] picks); everything else always lives on the scratch drive: the runroot
/// is runtime state (locks, mount bookkeeping) that must never outlive the VM, and the toolchain
/// rootfs is mounted READ-ONLY, so buildah's default `/var/tmp` build-context overlay and any
/// `$HOME` state need the writable scratch fs instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Buildah {
    pub root: PathBuf,
    pub runroot: PathBuf,
    tmp: PathBuf,
    home: PathBuf,
}

impl Buildah {
    /// A store at `root`, with its runtime state under `scratch` (the scratch drive's build
    /// dir, the parent of the layers dir).
    pub fn new(root: PathBuf, scratch: &Path) -> Self {
        Buildah {
            root,
            runroot: scratch.join("containers/run"),
            tmp: scratch.join("tmp"),
            home: scratch.join("home"),
        }
    }

    /// A `buildah` command pinned to this store, with TMPDIR/HOME on scratch.
    pub fn cmd(&self) -> Command {
        for dir in [&self.root, &self.runroot, &self.tmp, &self.home] {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut cmd = Command::new("buildah");
        cmd.arg("--root")
            .arg(&self.root)
            .arg("--runroot")
            .arg(&self.runroot)
            // Every command names the driver, so the first one to touch a new store (the GC
            // probe, now) creates it as the build expects. Native overlay only: the guest
            // kernel has OVERLAY_FS, and the toolchain's storage.conf (containers-common) sets
            // no `mount_program`, so a store the kernel's overlay rejects fails the command —
            // buildah never falls back to the fuse-overlayfs the image also carries.
            .arg("--storage-driver")
            .arg("overlay");
        cmd.env("TMPDIR", &self.tmp).env("HOME", &self.home);
        cmd
    }

    /// `buildah <args>` run to completion; `Err` (with the tool's output) unless it succeeds.
    pub fn run<I, S>(&self, what: &str, args: I) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut cmd = self.cmd();
        cmd.args(args);
        run(what, cmd)
    }

    /// `buildah <args>`'s stdout; `Err` unless it succeeds.
    pub fn capture<I, S>(&self, what: &str, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut cmd = self.cmd();
        cmd.args(args);
        capture(what, cmd)
    }
}

/// What a finished command printed (stdout then stderr), for parsing whatever its outcome.
pub(super) fn combined(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Run a command to completion, capturing combined output so a failure surfaces the tool's
/// actual error (buildah's stderr otherwise vanishes to the VM console; it is copied there
/// too). Every process the command started is killed once it exits ([`supervise`]). Returns
/// the output whatever the outcome; the caller decides what a failure means.
pub(super) fn output(what: &str, cmd: Command) -> Result<Output> {
    Ok(supervise::run(what, cmd, None)?.output)
}

/// The error for a command that exited unsuccessfully: its status and the last 40 lines of
/// what it printed.
pub(super) fn failure(what: &str, out: &Output) -> anyhow::Error {
    anyhow::anyhow!("{what} failed: {}\n{}", out.status, tail(out))
}

/// The last 40 lines a command printed.
pub(super) fn tail(out: &Output) -> String {
    let all = combined(out);
    let lines: Vec<&str> = all.lines().collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}

/// Run a command to completion; `Err` (with its output's tail) unless it succeeds.
pub(super) fn run(what: &str, cmd: Command) -> Result<()> {
    let out = output(what, cmd)?;
    if !out.status.success() {
        return Err(failure(what, &out));
    }
    Ok(())
}

/// Run a command, returning its stdout (trimmed by the caller). Fails on non-zero.
pub(super) fn capture(what: &str, cmd: Command) -> Result<String> {
    let out = output(what, cmd)?;
    if !out.status.success() {
        anyhow::bail!(
            "{what} failed: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::Buildah;
    use std::path::Path;

    #[test]
    fn runtime_state_stays_on_scratch_whatever_the_root() {
        let b = Buildah::new("/cache/containers/storage".into(), Path::new("/scratch/b"));
        assert_eq!(b.root, Path::new("/cache/containers/storage"));
        assert_eq!(b.runroot, Path::new("/scratch/b/containers/run"));
        assert_eq!(b.tmp, Path::new("/scratch/b/tmp"));
        assert_eq!(b.home, Path::new("/scratch/b/home"));
    }
}

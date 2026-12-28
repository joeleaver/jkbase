//! A VM whose Firecracker is kept from the guest's I/O around a move's pause ([`io_hold`]), and the
//! promise that it gets it back.
//!
//! A mark says so from before the first drive is held until all are known to be let go of, and names
//! the socket: whatever ends a move, a server's death too, somebody lifts the hold as long as that
//! Firecracker lives. On a tmpfs, as [`doubt`](super::doubt)'s: after a reboot there is no such VM.

use super::MARKS;
use crate::adoption::proc_alive_at;
use anyhow::{Context, Result, bail};
use jkbase_orch::io_hold;
use jkbase_orch::pause::{ANSWER_WAIT, Api};
use jkbase_orch::vm::FcProcess;
use std::io::{ErrorKind, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{error, info, warn};

const MARK: &str = "jkbase-disk-held-";
/// For the guest to use up the one request that each hold lets pass. One that asks nothing of its disk
/// in this time hardly does so in the millisecond before the pause.
const SETTLE: Duration = Duration::from_millis(50);
const RETRY: Duration = Duration::from_secs(1);

/// Which Firecracker, and where its mark is.
#[derive(Debug, Clone)]
pub(crate) struct Quiet {
    dir: PathBuf,
    pid: u32,
    starttime: u64,
}

impl Quiet {
    /// For the moves of a jailed VM. An app's Firecracker is left to do its I/O as ever.
    pub(crate) fn of(fc: &FcProcess, is_jailed: bool) -> Option<Self> {
        is_jailed.then(|| Self::at(Path::new(MARKS), fc.pid, fc.starttime))
    }

    pub(super) fn at(dir: &Path, pid: u32, starttime: u64) -> Self {
        Self {
            dir: dir.into(),
            pid,
            starttime,
        }
    }

    fn mark(&self) -> PathBuf {
        self.dir
            .join(format!("{MARK}{}-{}", self.pid, self.starttime))
    }

    /// Hold the VM's I/O until the answer is dropped. After an error nothing is held, or it is being
    /// lifted.
    pub(super) fn hold<'a>(&'a self, api: &'a Api) -> Result<Holding<'a>> {
        let made = std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(self.mark());
        let mut mark = match made {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                bail!("the VM's disks are still held from an earlier move")
            }
            made => made.context("the mark of a hold")?,
        };
        let holding = Holding { quiet: self, api };
        mark.write_all(api.socket.as_os_str().as_bytes())
            .context("the mark of a hold")?;
        io_hold::hold(api, ANSWER_WAIT).context("ahead of the pause")?;
        std::thread::sleep(SETTLE);
        Ok(holding)
    }

    fn lift(&self, api: &Api, wait: Duration) -> Result<()> {
        if proc_alive_at(self.pid, self.starttime) {
            io_hold::lift(api, wait)?;
        }
        match std::fs::remove_file(self.mark()) {
            // Another lifted it too: the server that starts asks each VM, whatever its mark says.
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            done => done.context("the mark of a hold"),
        }
    }

    /// Of a jailed VM that a server left: its mark may be lost, or not to be read.
    pub(crate) fn lift_if_held(self, api: Api) {
        if self.lift(&api, Duration::from_secs(1)).is_err() {
            self.lift_in_the_end(api);
        }
    }

    /// On a thread of its own, until it is done or the VM is gone.
    fn lift_in_the_end(self, api: Api) {
        let pid = self.pid;
        let tries = move || {
            let mut n = 0u32;
            while let Err(e) = self.lift(&api, ANSWER_WAIT) {
                // At once, and then about every minute at most.
                if n.is_multiple_of(60) {
                    error!(pid, error = %format!("{e:#}"), "a VM's disks are held after its move: tried until it is lifted");
                }
                n += 1;
                std::thread::sleep(RETRY);
            }
            info!(pid, "a VM's disks are no longer held");
        };
        let named = std::thread::Builder::new().name("vm-disk-lift".into());
        if let Err(e) = named.spawn(tries) {
            error!(pid, error = %e, "a VM's disks may stay held until the server restarts");
        }
    }
}

/// While it lives, the guest's I/O waits.
#[derive(Debug)]
pub(super) struct Holding<'a> {
    quiet: &'a Quiet,
    api: &'a Api,
}

impl Drop for Holding<'_> {
    fn drop(&mut self) {
        // A slow answer is waited for on another thread: the VM's lock is held here.
        if self.quiet.lift(self.api, Duration::from_secs(1)).is_err() {
            self.quiet.clone().lift_in_the_end(self.api.clone());
        }
    }
}

/// What a server that died left held, by the marks in `dir`. Waits for no VM. One that can't be read
/// stays, and keeps no other from being lifted.
pub(crate) fn lift_the_left(dir: &Path) -> std::io::Result<()> {
    for f in std::fs::read_dir(dir)? {
        let f = f?;
        let name = f.file_name();
        let run = name.to_str().and_then(|n| n.strip_prefix(MARK));
        let run = run.and_then(|r| r.split_once('-'));
        let Some((Ok(pid), Ok(starttime))) = run.map(|(p, s)| (p.parse(), s.parse())) else {
            continue;
        };
        if !proc_alive_at(pid, starttime) {
            std::fs::remove_file(f.path())?;
            continue;
        }
        let socket = match std::fs::read(f.path()) {
            Ok(socket) => socket,
            Err(e) => {
                error!(pid, error = %e, "where a VM's disks are held can't be read");
                continue;
            }
        };
        if socket.is_empty() {
            // The server died before it held anything.
            std::fs::remove_file(f.path())?;
            continue;
        }
        warn!(pid, "the server before died while it held this VM's disks");
        let api = Api {
            socket: std::ffi::OsString::from_vec(socket).into(),
            pid: Some(pid),
        };
        Quiet::at(dir, pid, starttime).lift_in_the_end(api);
    }
    Ok(())
}

#[cfg(test)]
#[path = "quiet_tests.rs"]
mod tests;

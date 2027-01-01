//! Who has a disk on the machine this runs on ([`Holders`]). All of it is read from the kernel: no
//! record of a server that is gone is believed. What can't be read is an error, not "nobody".

use crate::vm_launch::{Launcher, earlier};
use crate::vm_runtime::exited;
use anyhow::{Context, Result, anyhow, ensure};
use async_trait::async_trait;
use jkbase_common::vm_paths;
use jkbase_common::vm_role::split_vm_id;
use jkbase_offsite::restore_disk::free::{Holders, OpenElsewhere};
use jkbase_substrate::disk_copy::Place;
use jkbase_substrate::{loops_on_only, release_only};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long the VM's end may take, and then its loops' release. Both wait for the guest's pages to be
/// written, on a slow disk for long; and nobody waits for us, while giving up leaves the app down.
const LET_GO: Duration = Duration::from_secs(120);
const SOCKET: &str = "firecracker.sock";

pub(super) struct Machine {
    data: PathBuf,
    /// `/proc`, except in tests.
    proc: PathBuf,
    launcher: Launcher,
}

impl Machine {
    pub(super) fn new(data: &Path) -> Self {
        Self {
            data: data.into(),
            proc: "/proc".into(),
            launcher: Launcher::without_server(data),
        }
    }

    /// The processes that are the VM `vm`. An error if one looks like it and isn't this data
    /// directory's: ending the VM would end that one too.
    fn processes(&self, vm: &str) -> Result<BTreeSet<u32>> {
        let mut all = self.in_jail(vm)?;
        all.extend(self.by_socket(vm)?);
        Ok(all)
    }

    /// Those of an earlier start that [`Launcher::reap`] would kill, told as it tells them ([`earlier`]):
    /// by `/<id>/` whole in their command line, so never a longer id's or another role's.
    fn by_socket(&self, vm: &str) -> Result<BTreeSet<u32>> {
        let segment = format!("/{vm}/{SOCKET}");
        let dir = vm_paths::run(&self.data, vm).join(vm);
        let mut found = BTreeSet::new();
        for pid in pids(&self.proc)? {
            let Some(line) = unless_gone(std::fs::read(self.proc.join(format!("{pid}/cmdline"))))?
            else {
                continue;
            };
            let line = String::from_utf8_lossy(&line);
            // As `pgrep` joins them.
            if !line.replace('\0', " ").contains(&segment) {
                continue;
            }
            if !earlier::is_one(&self.proc, pid).map_err(|e| anyhow!(e))? {
                continue;
            }
            let mut args = line.split('\0').skip_while(|a| *a != "--api-sock");
            let at = args.nth(1).map(Path::new).filter(|p| p.is_absolute());
            let at = at.filter(|p| p.ends_with(SOCKET)).and_then(Path::parent);
            let same = match at {
                Some(at) => at
                    .canonicalize()
                    .ok()
                    .is_some_and(|at| dir.canonicalize().ok() == Some(at)),
                None => false,
            };
            ensure!(
                same,
                "process {pid} names {segment} in its command line and is no VM of {}",
                self.data.display()
            );
            found.insert(pid);
        }
        Ok(found)
    }

    /// Those in the jail's cgroup, which is the same for every data directory: so each must have a chroot
    /// of this one as its root.
    fn in_jail(&self, vm: &str) -> Result<BTreeSet<u32>> {
        let pids = self.launcher.jail_processes(vm)?;
        let mut roots = Vec::new();
        for root in self.launcher.chroot_roots(vm)? {
            roots.extend(unless_gone(root.metadata())?.map(|m| (m.dev(), m.ino())));
        }
        for pid in &pids {
            let root = self.proc.join(format!("{pid}/root")).metadata();
            let root = root.with_context(|| format!("where process {pid} of its jail runs"))?;
            ensure!(
                roots.contains(&(root.dev(), root.ino())),
                "process {pid} is in the jail of its name and is no VM of {}",
                self.data.display()
            );
        }
        Ok(pids.into_iter().collect())
    }

    /// The processes that have the block device `rdev` open.
    fn users(&self, rdev: u64) -> Result<BTreeSet<u32>> {
        let mut users = BTreeSet::new();
        for pid in pids(&self.proc)? {
            let dir = self.proc.join(format!("{pid}/fd"));
            let what = || format!("what process {pid} has open");
            let Some(open) = unless_gone(std::fs::read_dir(dir)).with_context(what)? else {
                continue;
            };
            for fd in open {
                let Some(fd) = unless_gone(fd).with_context(what)? else {
                    break;
                };
                let file = unless_gone(std::fs::metadata(fd.path())).with_context(what)?;
                if file.is_some_and(|m| m.rdev() == rdev) {
                    users.insert(pid);
                }
            }
        }
        Ok(users)
    }
}

#[async_trait(?Send)]
impl Holders for Machine {
    fn look(&self, vm: &str, image: &Path) -> Result<bool> {
        // A VM may run on a disk that was deleted or replaced: its loop is the last way to that.
        let on = loops_on_only(image)?;
        let areas =
            vm_paths::data_disks(&self.data, split_vm_id(vm).1).with_file_name("disk-areas");
        ensure!(
            !Place::new(areas).has(vm)?,
            "a backup of it was cut short, and its devices are left. The server clears them away once it \
             runs: start it, see that they are gone (docs/restore-control.md says how), and stop it again"
        );
        let own = self.processes(vm)?;
        for dev in &on {
            unclaimed(Path::new(dev))?;
            let rdev = std::fs::metadata(dev)?.rdev();
            let others: Vec<_> = self
                .users(rdev)?
                .difference(&own)
                .map(u32::to_string)
                .collect();
            if !others.is_empty() {
                let others = others.join(", ");
                let said = format!("{dev} is open in process {others}, which is not its VM");
                return Err(OpenElsewhere(said).into());
            }
        }
        Ok(!own.is_empty())
    }

    async fn end(&self, vm: &str) -> Result<()> {
        // A reap that is tried again no longer sees one that is exiting, as it has lost its command line.
        let own = self.processes(vm)?;
        let until = Instant::now() + LET_GO;
        loop {
            let reaped = self.launcher.reap(vm).await.map_err(|e| anyhow!(e));
            let gone = own.iter().all(|pid| exited(&self.proc, *pid));
            match reaped {
                Ok(()) if gone => break,
                r if Instant::now() > until => {
                    r?;
                    return Err(anyhow!("it is still exiting: {own:?}"));
                }
                _ => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        self.launcher.jail_is_clear(vm)?;
        let left = self.processes(vm)?;
        ensure!(left.is_empty(), "it still runs: {left:?}");
        Ok(())
    }

    async fn release(&self, image: &Path) -> Result<()> {
        Ok(release_only(image, LET_GO).await?)
    }
}

/// Refuse a device that is mounted or that device-mapper has: those claim it, a VM doesn't.
fn unclaimed(dev: &Path) -> Result<()> {
    let excl = File::options()
        .read(true)
        .custom_flags(libc::O_EXCL)
        .open(dev);
    match excl {
        Err(e) if e.kind() == ErrorKind::ResourceBusy => Err(anyhow!(
            "{} is mounted, or under another device",
            dev.display()
        )),
        r => r.map(|_| ()).with_context(|| dev.display().to_string()),
    }
}

fn pids(proc: &Path) -> Result<Vec<u32>> {
    let mut pids = Vec::new();
    for e in std::fs::read_dir(proc).with_context(|| proc.display().to_string())? {
        pids.extend(e?.file_name().to_str().and_then(|n| n.parse::<u32>().ok()));
    }
    Ok(pids)
}

/// `None` if the process, or what it had, went while we looked.
fn unless_gone<T>(r: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match r {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[path = "holders_tests.rs"]
mod tests;

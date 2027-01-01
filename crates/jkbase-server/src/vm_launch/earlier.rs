//! The VMs of [`Kind::Earlier`](super::Kind::Earlier): one is found by its command line, which has the
//! VM's API socket as `--api-sock …/<vm id>/firecracker.sock`.
//!
//! P0-KIND: a command line is the process's own to write, and every VM's names such a path. So a process
//! counts only by what the kernel says of its ids and its cgroup, each of which has to fit. One that
//! doesn't is none of this kind's business, neither to be adopted nor to be killed, whatever it calls
//! itself.

use super::roles::parent_cgroup;
use crate::vm_identity::VmRole;
use crate::vm_runtime::exited;
use futures_util::future::join_all;
use jkbase_orch::vm::FcProcess;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

const DIES_WITHIN: Duration = Duration::from_secs(5);
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// The user and group id of this kind. Nothing that a guest could start has them.
pub(crate) fn known_ids() -> (u32, u32) {
    // SAFETY: neither can fail or touches memory.
    unsafe { (libc::getuid(), libc::getgid()) }
}

/// `None`: the process is gone.
fn read(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            Ok(None)
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Whether process `pid` is of this kind. `proc` is `/proc`, except in tests.
pub(crate) fn is_one(proc: &Path, pid: u32) -> Result<bool, String> {
    let dir = proc.join(pid.to_string());
    let (Some(status), Some(cgroup)) = (read(&dir.join("status"))?, read(&dir.join("cgroup"))?)
    else {
        return Ok(false);
    };
    let (status, cgroup) = (
        String::from_utf8_lossy(&status),
        String::from_utf8_lossy(&cgroup),
    );
    Ok(ids_are(&status, known_ids()) && !is_currents(&cgroup))
}

/// Real, effective, saved and filesystem ids, of a `/proc/<pid>/status`.
fn ids_are(status: &str, (uid, gid): (u32, u32)) -> bool {
    let all = |key: &str, want: u32| {
        let line = status.lines().find_map(|l| l.strip_prefix(key));
        let ids: Vec<&str> = line.unwrap_or_default().split_whitespace().collect();
        ids.len() == 4 && ids.iter().all(|id| id.parse() == Ok(want))
    };
    all("Uid:", uid) && all("Gid:", gid)
}

/// Whether it is a cgroup of the current kind's, by the first directory alone: below it a leaf has a
/// project's name, which may be any.
fn is_currents(cgroup: &str) -> bool {
    let first = |l: &str| Some(l.strip_prefix("0::/")?.split('/').next()?.to_string());
    let parent = cgroup.lines().find_map(first).unwrap_or_default();
    VmRole::ALL.iter().any(|r| parent_cgroup(*r) == parent)
}

/// Its arguments, or nothing for one that is exiting or the kernel's.
fn command_line(proc: &Path, pid: u32) -> Result<Vec<u8>, String> {
    let line = read(&proc.join(pid.to_string()).join("cmdline"))?;
    Ok(line.unwrap_or_default())
}

/// The API socket in the command line `line`, if it is the VM `id`'s. Only the argument that says so
/// counts: an editor or a `tail` may name the same path. Its last directory is the whole id, so that `a` is
/// never taken for `ab`, nor `shop.db` for `shopxdb`. It may be relative, as a jailer's is.
pub(crate) fn socket_of<'a>(line: &'a [u8], id: &str) -> Option<&'a Path> {
    let mut args = line.split(|b| *b == 0).skip_while(|a| *a != b"--api-sock");
    let socket = Path::new(OsStr::from_bytes(args.nth(1)?));
    let own = Path::new(id).join("firecracker.sock");
    socket.ends_with(own).then_some(socket)
}

/// Every process of this kind that runs as the VM `id`.
pub(crate) fn running(proc: &Path, id: &str) -> Result<Vec<FcProcess>, String> {
    let entries = std::fs::read_dir(proc).map_err(|e| format!("{}: {e}", proc.display()))?;
    let mut found = Vec::new();
    for entry in entries {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        // Before the rest is read: if that is another process's by then, nothing of it is killed.
        let Some(starttime) = starttime(proc, pid) else {
            continue;
        };
        if socket_of(&command_line(proc, pid)?, id).is_some() && is_one(proc, pid)? {
            found.push(FcProcess { pid, starttime });
        }
    }
    Ok(found)
}

fn starttime(proc: &Path, pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(proc.join(pid.to_string()).join("stat")).ok()?;
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse().ok()
}

/// Kill every process of this kind that runs as the VM `id`, whatever becomes of the others. `Ok` once
/// none does.
pub(super) async fn reap(id: &str) -> Result<(), String> {
    let proc = Path::new("/proc");
    let ends = join_all(running(proc, id)?.into_iter().map(ended)).await;
    let alive: Vec<String> = ends.into_iter().filter_map(Result::err).collect();
    if !alive.is_empty() {
        return Err(alive.join("; "));
    }
    // One that was being started meanwhile.
    match running(proc, id)?.is_empty() {
        true => Ok(()),
        false => Err(format!("a Firecracker for {id} was started meanwhile")),
    }
}

/// Kill `fc` and wait until its files are closed, for a few seconds. `Err`: it may still write.
pub(crate) async fn ended(fc: FcProcess) -> Result<(), String> {
    let proc = Path::new("/proc");
    let gone = || starttime(proc, fc.pid) != Some(fc.starttime) || exited(proc, fc.pid);
    fc.kill();
    let asked = tokio::time::Instant::now();
    while !gone() {
        if asked.elapsed() >= DIES_WITHIN {
            return Err(format!("Firecracker {} survived SIGKILL", fc.pid));
        }
        tokio::time::sleep(LOOK_AGAIN).await;
    }
    Ok(())
}

#[cfg(test)]
#[path = "earlier_tests.rs"]
pub(crate) mod tests;

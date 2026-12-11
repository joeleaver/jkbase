//! Open-file limits: room for the agent, the usual default for the tenant's processes.
//!
//! The kernel starts init with `RLIMIT_NOFILE` 1024 soft / 4096 hard, and the agent multiplexes
//! every host connection, in-VM relay (two fds per WebSocket, up to 256), DB splice and log pipe
//! through that one budget. As PID 1 the agent raises its own limit, as systemd does for itself,
//! and hands each server it spawns the conventional 1024 soft limit back (keeping the raised
//! hard limit, so an app that wants more can raise it itself): a soft limit over 1024 breaks
//! programs that still `select(2)` on fds past `FD_SETSIZE`.

use std::os::unix::process::CommandExt;

/// The agent's own soft and hard `RLIMIT_NOFILE`.
pub(crate) const AGENT_NOFILE: libc::rlim_t = 65536;
/// The soft limit each spawned tenant server starts with.
pub(crate) const CHILD_NOFILE_SOFT: libc::rlim_t = 1024;

/// Raise this process's open-file limit to [`AGENT_NOFILE`]. Only PID 1 (root) can raise its
/// hard limit; elsewhere the hard limit stays and the soft one goes as far as it allows.
pub(crate) fn raise_own() -> std::io::Result<libc::rlimit> {
    let mut cur = get()?;
    let want = libc::rlimit {
        rlim_cur: AGENT_NOFILE,
        rlim_max: AGENT_NOFILE.max(cur.rlim_max),
    };
    if set(&want).is_err() {
        // Not privileged to raise the hard limit: take what it allows.
        cur.rlim_cur = cur.rlim_max.min(AGENT_NOFILE).max(cur.rlim_cur);
        set(&cur)?;
    }
    get()
}

/// Have `cmd`'s child start with [`CHILD_NOFILE_SOFT`] soft (the agent's hard limit kept).
pub(crate) fn child_default(cmd: &mut std::process::Command) {
    let hard = get().map(|l| l.rlim_max).unwrap_or(CHILD_NOFILE_SOFT);
    let limit = libc::rlimit {
        rlim_cur: CHILD_NOFILE_SOFT.min(hard),
        rlim_max: hard,
    };
    // SAFETY: the closure only calls setrlimit(2), which is async-signal-safe, on a value
    // computed before the fork — no allocation or locking between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn get() -> std::io::Result<libc::rlimit> {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes into the struct we own.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(l)
}

fn set(l: &libc::rlimit) -> std::io::Result<()> {
    // SAFETY: plain syscall on a struct we own.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, l) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child gets the conventional soft limit whatever the agent's own is.
    #[test]
    fn a_child_starts_at_the_default_soft_limit() {
        // Raise our own soft limit first, so a child that merely inherited it would fail.
        let own = raise_own().unwrap();
        assert!(own.rlim_cur > CHILD_NOFILE_SOFT, "can't raise the test's limit: {own:?}");
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "ulimit -Sn"]);
        child_default(&mut cmd);
        let out = cmd.output().unwrap();
        assert!(out.status.success());
        let soft: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert_eq!(soft, CHILD_NOFILE_SOFT.min(get().unwrap().rlim_max));
    }
}

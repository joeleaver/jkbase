//! A Firecracker as a process, known by pid and start time (so a reused pid is never mistaken for it).

use anyhow::Result;

/// Process start time (jiffies since boot) from field 22 of `/proc/<pid>/stat`, or `None`
/// if the process is gone / unparseable. `comm` (field 2) is parenthesised and may contain
/// spaces and `)`, so split the tail AFTER the last `)` — field 22 is then index 19.
/// (Mirrors the substrate's `process_starttime`; orch can't depend on that crate.)
pub(crate) fn proc_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse().ok()
}

/// True iff `pid` is alive AND still the same incarnation as `starttime` (PID-reuse-proof).
pub(crate) fn proc_alive_at(pid: u32, starttime: u64) -> bool {
    matches!(proc_starttime(pid), Some(st) if st == starttime)
}

/// A Firecracker by pid and start time: enough to kill it while another holds its [`VmInstance`](crate::vm::VmInstance).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FcProcess {
    pub(crate) pid: u32,
    pub(crate) starttime: u64,
}

impl FcProcess {
    /// SIGKILL, without waiting for the exit. One that is gone already, its pid perhaps another's by
    /// now, is left alone.
    pub fn kill(self) {
        if proc_alive_at(self.pid, self.starttime) {
            // SAFETY: no memory is involved. The pid exists in `/proc`, so it is neither 0 nor
            // negative as a `pid_t`, which would address a group.
            unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

/// How long a stop waits for a killed Firecracker to be gone.
pub(crate) const STOP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Kill an adopted Firecracker and wait until it has exited. Not our child (`wait` would ECHILD):
/// SIGKILL by pid, then poll `/proc` pinned to the start time until the process is gone (or the pid
/// is recycled to a different incarnation, also "our FC is dead"). Bounded so a stuck /proc can't
/// hang the caller forever; `Err` = not confirmed dead.
pub(crate) async fn kill_and_confirm(fc_pid: u32, fc_starttime: u64) -> Result<()> {
    FcProcess {
        pid: fc_pid,
        starttime: fc_starttime,
    }
    .kill();
    let asked = tokio::time::Instant::now();
    while asked.elapsed() < STOP_WAIT {
        if !proc_alive_at(fc_pid, fc_starttime) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    anyhow::bail!("adopted FC pid {fc_pid} did not die within {STOP_WAIT:?} after SIGKILL")
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_helpers_track_self_and_reject_dead_or_reused() {
        let me = std::process::id();
        let st = proc_starttime(me).expect("self has a start time");
        assert!(st > 0);
        assert!(proc_alive_at(me, st)); // same incarnation
        assert!(!proc_alive_at(me, st.wrapping_add(1))); // pid reuse ⇒ different start time
        assert_eq!(proc_starttime(0), None); // /proc/0 never exists
        assert!(!proc_alive_at(4_000_000_000, 1)); // implausible pid
    }

    #[test]
    fn a_kill_by_pid_spares_the_next_owner_of_the_pid() {
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let pid = child.id();
        let starttime = proc_starttime(pid).unwrap();
        let earlier = starttime - 1;
        FcProcess {
            pid,
            starttime: earlier,
        }
        .kill();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(child.try_wait().unwrap().is_none());
        FcProcess { pid, starttime }.kill();
        assert!(!child.wait().unwrap().success());
    }
}

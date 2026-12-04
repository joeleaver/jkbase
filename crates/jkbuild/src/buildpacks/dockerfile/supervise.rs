//! Running a `buildah` command so that nothing it started outlives it.
//!
//! Spike S3: killing the `buildah` pid does NOT kill a `RUN` step's processes. Chroot
//! isolation makes no PID namespace, so the step's command is re-parented and keeps running —
//! using the network until the seal, and writing to the container store (on the cache drive)
//! after jkbuild has flushed it and reported it synced. A `RUN` step can also simply leave a
//! background process behind. So every command here runs in its own process group, and once
//! it has exited (or been stopped at its deadline) the whole tree is killed:
//!
//! - the process group (`kill(-pgid)`), which catches every descendant that didn't leave it;
//! - when jkbuild is the VM's init (PID 1), every other process in the VM (`kill(-1)`, which
//!   spares only the caller), catching one that called `setsid`. The build VM runs nothing
//!   else between commands: jkbuild runs one command at a time and nothing else is started.
//!   As init, jkbuild also reaps what it killed, so it can tell when the VM is clean.
//!
//! A tree that doesn't die within [`SWEEP_GRACE`] (a process stuck in uninterruptible sleep)
//! leaves [`left_survivors`] true for the rest of the build:
//! the survivor may still write to the container store, so the fetch phase must not report
//! the cache drive synced.

use anyhow::{Context, Result};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long a command stopped at its deadline gets to exit after `SIGTERM` before `SIGKILL`
/// (S3: buildah exits on `SIGTERM` at once; the bound is for a wedged one).
const TERM_GRACE: Duration = Duration::from_secs(15);
/// How long the killed tree gets to be gone, and its output pipes to close.
const SWEEP_GRACE: Duration = Duration::from_secs(10);
/// How often a running command is checked against its deadline.
const POLL: Duration = Duration::from_millis(100);

/// Some command's tree outlived its sweep (see [`left_survivors`]).
static SURVIVORS: AtomicBool = AtomicBool::new(false);

/// Whether any command this build ran left a process the sweep couldn't kill.
pub(super) fn left_survivors() -> bool {
    SURVIVORS.load(Ordering::SeqCst)
}

/// How a supervised command ended.
#[derive(Debug)]
pub(super) struct Run {
    pub output: Output,
    /// The deadline passed and the command was stopped.
    pub timed_out: bool,
}

/// Run `cmd` to completion (or until `until`), capturing its output, then kill every process
/// it left. Its stderr is copied to jkbuild's own (the console) once it ends.
pub(super) fn run(what: &str, mut cmd: Command, until: Option<Instant>) -> Result<Run> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so the group signal reaches every descendant that stays in it.
        .process_group(0);
    let mut child = cmd.spawn().with_context(|| format!("spawning `{what}`"))?;
    let pgid = child.id() as libc::pid_t;
    let (tx, rx) = mpsc::channel();
    let readers = [
        child.stdout.take().map(|p| spawn_reader(p, 0, tx.clone())),
        child.stderr.take().map(|p| spawn_reader(p, 1, tx.clone())),
    ];
    drop(tx);

    let (status, timed_out) = wait_until(&mut child, pgid, until)?;
    let swept = sweep(pgid);
    // The pipes close once every process holding them is gone; a survivor keeps one open, so
    // the wait for them is bounded too.
    let mut streams: [Vec<u8>; 2] = Default::default();
    let ends = Instant::now() + SWEEP_GRACE;
    let mut open = readers.iter().filter(|r| r.is_some()).count();
    while open > 0 {
        let left = ends.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((which, bytes)) => {
                streams[which] = bytes;
                open -= 1;
            }
            Err(_) => break,
        }
    }
    let [stdout, stderr] = streams;
    {
        use std::io::Write;
        let _ = std::io::stderr().write_all(&stderr);
    }
    if !(swept && open == 0) {
        SURVIVORS.store(true, Ordering::SeqCst);
        eprintln!("jkbuild: `{what}` left processes that could not be killed");
    }
    Ok(Run {
        output: Output {
            status,
            stdout,
            stderr,
        },
        timed_out,
    })
}

fn spawn_reader(
    mut pipe: impl Read + Send + 'static,
    which: usize,
    tx: mpsc::Sender<(usize, Vec<u8>)>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        let _ = tx.send((which, buf));
    })
}

/// Wait for `child`; at `until`, stop its process group (`SIGTERM`, then `SIGKILL` after
/// [`TERM_GRACE`]). Returns its status and whether it was stopped.
fn wait_until(
    child: &mut Child,
    pgid: libc::pid_t,
    until: Option<Instant>,
) -> Result<(ExitStatus, bool)> {
    loop {
        if let Some(status) = child.try_wait().context("waiting for a build command")? {
            return Ok((status, false));
        }
        if until.is_some_and(|u| Instant::now() >= u) {
            break;
        }
        std::thread::sleep(POLL);
    }
    signal_group(pgid, libc::SIGTERM);
    let killed_at = Instant::now() + TERM_GRACE;
    loop {
        if let Some(status) = child
            .try_wait()
            .context("waiting for a stopped build command")?
        {
            return Ok((status, true));
        }
        if Instant::now() >= killed_at {
            signal_group(pgid, libc::SIGKILL);
            let status = child.wait().context("waiting for a killed build command")?;
            return Ok((status, true));
        }
        std::thread::sleep(POLL);
    }
}

fn signal_group(pgid: libc::pid_t, signal: libc::c_int) {
    // SAFETY: plain syscall; a group that is already gone gives ESRCH, which is fine.
    unsafe {
        libc::kill(-pgid, signal);
    }
}

/// Kill whatever the command left and wait (bounded) until it is gone. `true` when nothing is
/// left.
fn sweep(pgid: libc::pid_t) -> bool {
    signal_group(pgid, libc::SIGKILL);
    if std::process::id() == 1 {
        // SAFETY: as init, `kill(-1)` signals every process but this one.
        unsafe {
            libc::kill(-1, libc::SIGKILL);
        }
        return reap_all(Instant::now() + SWEEP_GRACE);
    }
    // Not init (a test or a manual run): only the group can be swept, and its members are not
    // ours to reap; it is gone when signalling it finds no one.
    let ends = Instant::now() + SWEEP_GRACE;
    loop {
        // SAFETY: signal 0 only checks that the group exists.
        let alive = unsafe { libc::kill(-pgid, 0) } == 0;
        if !alive {
            return true;
        }
        if Instant::now() >= ends {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// As init: reap every child (the killed orphans were re-parented to us) until none is left
/// (`ECHILD`) or `ends`. `true` when none is left.
fn reap_all(ends: Instant) -> bool {
    loop {
        let mut status = 0;
        // SAFETY: plain syscall; reaps any exited child without blocking.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid > 0 {
            continue;
        }
        if pid < 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
        }
        if Instant::now() >= ends {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn a_command_runs_to_completion_with_its_output() {
        let run = run("sh", sh("echo out; echo err >&2; exit 3"), None).unwrap();
        assert_eq!(run.output.status.code(), Some(3));
        assert_eq!(run.output.stdout, b"out\n");
        assert_eq!(run.output.stderr, b"err\n");
        assert!(!run.timed_out && !left_survivors());
    }

    #[test]
    fn a_background_process_left_behind_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // The left-behind process keeps the output pipes open: the run must not wait for it.
        let script = format!("sleep 300 & echo $! > {}; exit 0", pidfile.display());
        let started = Instant::now();
        let run = run("sh", sh(&script), None).unwrap();
        assert!(started.elapsed() < Duration::from_secs(60));
        assert!(run.output.status.success() && !left_survivors());
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(gone(pid), "the background sleep must be dead");
    }

    #[test]
    fn the_deadline_stops_the_whole_tree() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        // A child that ignores SIGTERM, under a parent that waits for it: SIGKILL must reach it.
        let script = format!(
            "sh -c 'trap \"\" TERM; sleep 300' & echo $! > {}; wait",
            pidfile.display()
        );
        let until = Instant::now() + Duration::from_millis(500);
        let run = run("sh", sh(&script), Some(until)).unwrap();
        assert!(run.timed_out);
        assert!(!left_survivors());
        let pid: libc::pid_t = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(gone(pid));
    }

    /// Whether `pid` has exited (a zombie not yet reaped by its new parent counts as gone).
    fn gone(pid: libc::pid_t) -> bool {
        let ends = Instant::now() + Duration::from_secs(10);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let state = stat
                .rsplit(')')
                .next()
                .and_then(|s| s.split_whitespace().next());
            if matches!(state, None | Some("Z") | Some("X")) {
                return true;
            }
            if Instant::now() >= ends {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

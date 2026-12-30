//! Running [`child`] from the server: in the operator's cgroup, whose disk traffic is held down on
//! hard disks, with an empty environment and nothing open but the file and its copy.

use super::child;
use super::sandbox::CPU_SECS;
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

/// How to start the child.
#[derive(Clone, Debug)]
pub struct Program {
    pub path: PathBuf,
    /// Before the child's own arguments.
    pub args: Vec<OsString>,
    /// The cgroup it joins before it runs; if it can't, it doesn't run.
    pub cgroup: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Ended {
    Done,
    /// No copy of this content, now or later: it hardly shrinks, or takes more than it may.
    NotWorthIt,
}

impl Program {
    /// The SHA-256 of `file`, in hex. The CPU time it took is added to `cpu`, here and below, also
    /// of a run that failed.
    pub(super) fn hash(&self, file: &File, cpu: &mut Duration) -> io::Result<String> {
        let mut child = (self.command(file, None)?)
            .arg("hash")
            .stdout(Stdio::piped())
            .spawn()?;
        let mut hash = String::new();
        let read = match child.stdout.take() {
            Some(out) => out.take(64).read_to_string(&mut hash),
            None => Ok(0),
        };
        let status = wait(&child, cpu)?;
        read?;
        match ended(status)? {
            Ended::Done if hash.len() == 64 => Ok(hash),
            _ => Err(io::Error::other(format!("no hash: {status}"))),
        }
    }

    /// Write the copy of `file`, of `size` bytes and hash `hash`, to the empty file `to`.
    pub(super) fn compress(
        &self,
        file: &File,
        (size, hash): (u64, &str),
        how: &str,
        to: File,
        cpu: &mut Duration,
    ) -> io::Result<Ended> {
        let child = (self.command(file, Some(size))?)
            .args([how, &size.to_string(), hash])
            .stdout(to)
            .spawn()?;
        ended(wait(&child, cpu)?)
    }

    fn command(&self, file: &File, most_output: Option<u64>) -> io::Result<Command> {
        // The descriptor's copy shares its offset.
        let mut input = file.try_clone()?;
        input.rewind()?;
        let procs = match &self.cgroup {
            Some(dir) => {
                let procs = dir.join("cgroup.procs");
                Some(CString::new(procs.as_os_str().as_bytes()).map_err(io::Error::other)?)
            }
            None => None,
        };
        let mut command = Command::new(&self.path);
        command
            .args(&self.args)
            .env_clear()
            .stdin(input)
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe calls between fork and exec, on memory made before it.
        unsafe {
            command.pre_exec(move || {
                if let Some(procs) = &procs {
                    let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                    if fd < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let joined = libc::write(fd, b"0".as_ptr().cast(), 1);
                    let error = io::Error::last_os_error();
                    libc::close(fd);
                    if joined != 1 {
                        return Err(error);
                    }
                }
                if let Some(most) = most_output {
                    let most = libc::rlimit {
                        rlim_cur: most,
                        rlim_max: most,
                    };
                    if libc::setrlimit(libc::RLIMIT_FSIZE, &most) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(command)
    }
}

/// Wait for `child`, and add the CPU time it took to `cpu`. It ends by itself: its CPU time is limited, and it
/// waits for nothing but the disk.
fn wait(child: &std::process::Child, cpu: &mut Duration) -> io::Result<ExitStatus> {
    let mut status = 0;
    // SAFETY: an all-zero `rusage` is valid for the kernel to overwrite.
    let mut used: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: both pointers are live; the pid is our child's, waited for nowhere else.
        let pid = unsafe { libc::wait4(child.id() as libc::pid_t, &mut status, 0, &mut used) };
        if pid >= 0 {
            break;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    *cpu += time(used.ru_utime) + time(used.ru_stime);
    Ok(ExitStatus::from_raw(status))
}

/// What an exit says of the content. `Err`: nothing, it may go better another time.
fn ended(status: ExitStatus) -> io::Result<Ended> {
    match (status.code(), status.signal()) {
        (Some(child::DONE), _) => Ok(Ended::Done),
        (Some(child::NOT_WORTH_IT), _) => Ok(Ended::NotWorthIt),
        // The copy outgrew the file, the time is up, or the memory.
        (_, Some(libc::SIGXFSZ)) => Ok(Ended::NotWorthIt),
        (_, Some(signal @ (libc::SIGXCPU | libc::SIGABRT))) => {
            tracing::info!(
                signal,
                limit_secs = CPU_SECS,
                "static file not compressed: over a limit"
            );
            Ok(Ended::NotWorthIt)
        }
        _ => Err(io::Error::other(format!(
            "the compressor ended with {status}"
        ))),
    }
}

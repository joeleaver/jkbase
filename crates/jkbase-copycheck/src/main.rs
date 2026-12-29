//! `/init` of the microVM that opens one copy of a backup for the keeper and says whether it is
//! good (docs/cold-storage-tier-design.md, "How a copy is opened").
//!
//! The copy is a tenant's bytes, and this is the only place they are parsed. Whoever wrote them
//! may come to run code here: there is no network, no other copy and no key in this VM, and
//! all that leaves it is one 4 KiB [`Answer`] about this copy.
//!
//! PID 1 mounts, starts itself again as the judge, writes down the judge's answer and restarts
//! the machine, which ends the VM. The judge is a process of its own so that one that dies (out
//! of memory, a crash) still gets an answer: it says nothing about the copy.

mod database;
mod disk;
mod engine;
mod guest_root;
mod http;
mod judge;
mod mail;
mod mail_log;
mod mail_names;
mod mail_store;
mod overlay;
mod reap;

use anyhow::{Context, Error, Result, ensure};
use jkbase_common::copy_check::{ANSWER_LEN, Answer, DEV_ANSWER, DEV_SCRATCH};
use std::ffi::CString;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

const SCRATCH: &str = "/scratch";

fn main() {
    if std::env::args().nth(1).as_deref() == Some("judge") {
        let answer = judge::answer();
        let _ = std::io::stdout().write_all(&answer.encode());
        return;
    }
    if std::process::id() != 1 {
        eprintln!("this is the init of the backup keeper's check VM; it does nothing elsewhere");
        std::process::exit(2);
    }
    let answer = supervise().unwrap_or_else(|e| Answer::CouldNotTell(format!("{e:#}")));
    if let Err(e) = write_answer(&answer) {
        eprintln!("no answer written: {e:#}");
    }
    // SAFETY: no memory is involved. `reboot=k` makes Firecracker exit on it.
    unsafe {
        libc::sync();
        libc::reboot(libc::RB_AUTOBOOT);
    }
}

fn supervise() -> Result<Answer> {
    // The kernel may have done it itself (CONFIG_DEVTMPFS_MOUNT).
    if !std::path::Path::new(DEV_ANSWER).exists() {
        mount("devtmpfs", "/dev", "devtmpfs", 0, "")?;
    }
    mount("proc", "/proc", "proc", 0, "")?;
    mount(DEV_SCRATCH, SCRATCH, "ext4", libc::MS_NOATIME, "")?;
    let mut judge = Command::new("/proc/self/exe")
        .arg("judge")
        .stdout(Stdio::piped())
        .spawn()
        .context("starting the judge")?;
    let mut said = Vec::new();
    let out = judge.stdout.take().context("the judge has no output")?;
    out.take(ANSWER_LEN as u64 + 1).read_to_end(&mut said)?;
    let status = judge.wait()?;
    Ok(match (Answer::decode(&said), status.signal()) {
        (Some(answer), None) if status.success() => answer,
        (_, Some(libc::SIGKILL)) => Answer::CouldNotTell("the check ran out of memory".into()),
        _ => Answer::CouldNotTell(format!("the check died: {status}")),
    })
}

fn write_answer(answer: &Answer) -> Result<()> {
    let mut f = std::fs::OpenOptions::new().write(true).open(DEV_ANSWER)?;
    f.write_all(&answer.encode())?;
    Ok(f.sync_all()?)
}

fn mount(what: &str, at: &str, kind: &str, flags: libc::c_ulong, data: &str) -> Result<()> {
    let c = |s: &str| CString::new(s).context("a NUL in a mount");
    let (w, a, k, d) = (c(what)?, c(at)?, c(kind)?, c(data)?);
    // SAFETY: four NUL-terminated strings that outlive the call.
    let r = unsafe { libc::mount(w.as_ptr(), a.as_ptr(), k.as_ptr(), flags, d.as_ptr().cast()) };
    let e = std::io::Error::last_os_error();
    ensure!(
        r == 0,
        Error::from(e).context(format!("mounting {what} at {at}"))
    );
    Ok(())
}

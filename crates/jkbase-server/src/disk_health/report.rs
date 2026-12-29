//! The file an operator reads after a hang, beside the agent watchdog's: what each look saw, the state of
//! Firecracker's threads, and the end of the console, which the guest wrote.

use super::aside::{Aside, NotDone};
use super::check::{DOUBT, Outcome, World};
use super::judge::Verdict;
use super::vms::{Vm, Vms};
use crate::agent_watchdog::diagnostics::{CONSOLE_TAIL, console_tail, process_report, prune};
use crate::vm_identity::split_vm_id;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;
use tracing::{info, warn};

const KIND: &str = "disk-hang-";
/// After this the log says that it takes long.
const WRITE_WAIT: Duration = Duration::from_secs(30);

/// One VM's never waits for another's, of the same project either.
pub(super) fn slot(id: &str) -> String {
    format!("report {id}")
}

/// Write one, if `id` still is the VM that was looked at. `None`: there is none, and the log says why.
pub(super) async fn write(
    vms: Arc<Vms>,
    id: String,
    incarnation: u64,
    o: Outcome,
) -> Option<PathBuf> {
    // It would hang as well. One that was just begun, for another VM's sake, says nothing yet.
    if let Some(waits) = vms.own_disk.waits().filter(|w| *w >= DOUBT) {
        warn!(vm = %id, ?waits, "disk check: no report now, the host's own write waits");
        return None;
    }
    let vm = match vms.vm(&id).await {
        Ok(vm) if vm.incarnation == incarnation => vm,
        _ => {
            info!(vm = %id, "disk check: no report now, the VM is changing or can't be looked up");
            return None;
        }
    };
    // Waited for to its end: whoever tries again while it goes on would have two of one hang.
    let work = (vms.aside).try_run(slot(&id), Duration::MAX, move || save(&vm, &o));
    let mut work = std::pin::pin!(work);
    let done = match timeout(WRITE_WAIT, &mut work).await {
        Ok(done) => done,
        Err(_) => {
            warn!(vm = %id, "disk check: the report isn't written yet, its write goes on");
            work.await
        }
    };
    match done {
        Ok(Ok(path)) => {
            info!(vm = %id, report = %path.display(), "disk check: report written");
            return Some(path);
        }
        Ok(Err(e)) => warn!(vm = %id, error = %e, "disk check: no report, its write failed"),
        Err(NotDone::Taken) => {
            warn!(vm = %id, "disk check: no report now, an earlier one of this VM is still being written")
        }
        Err(NotDone::Late | NotDone::Lost) => {
            warn!(vm = %id, "disk check: no report, its writer is gone")
        }
    }
    None
}

/// What was done about it, at the end of the report at `path`. Never makes a file: that one may have been
/// one too many meanwhile.
pub(super) async fn add(aside: &Aside, id: &str, path: PathBuf, line: String) {
    let work = move || {
        let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
        writeln!(file, "{} {line}", crate::platform::unix_now())
    };
    let done = aside.try_run(slot(id), WRITE_WAIT, work).await;
    let why = match done {
        Ok(Ok(())) => return,
        Ok(Err(e)) => e.to_string(),
        Err(e) => format!("{e:?}"),
    };
    warn!(vm = %id, error = %why, "disk check: a step isn't in the report");
}

fn save(vm: &Vm, o: &Outcome) -> std::io::Result<PathBuf> {
    let dir = vm.data_dir.join("diagnostics").join(split_vm_id(&vm.id).0);
    let console = safe_tail(&console_tail(&vm.console_log));
    let text = text(&vm.id, o, &process_report(vm.fc.pid), &console);
    store(&dir, &text, crate::platform::unix_now())
}

fn text(id: &str, o: &Outcome, process: &str, console: &str) -> String {
    let mut r = String::new();
    let role = split_vm_id(id).1;
    let _ = writeln!(r, "disk check report for {id} ({role:?})");
    let _ = writeln!(r, "verdict: {:?} after {:?}", o.verdict, o.took);
    if o.verdict == Verdict::Silent {
        let _ = writeln!(
            r,
            "the agent didn't answer, which says nothing about the disk"
        );
    }
    let _ = writeln!(
        r,
        "what was done about it, if anything, is at the end\n\n== looks (oldest first) =="
    );
    let begun = o.looks.first().map(|l| l.at);
    for l in &o.looks {
        let at = begun.map(|b| l.at.duration_since(b)).unwrap_or_default();
        let _ = write!(r, "{:.1}s {:?}", at.as_secs_f64(), l.answer);
        if let Some(s) = &l.signals {
            let _ = write!(
                r,
                "; cpu {:?} us; firecracker answers: {}; waits for a disk: {}; {:?}",
                s.cpu, s.firecracker_answers, s.waits_for_disk, s.device
            );
        }
        r.push('\n');
    }
    let _ = writeln!(r, "\n== firecracker process ==\n{process}");
    let _ = writeln!(r, "== console.log tail (the guest's words) ==\n{console}");
    // Also of a silence, which gets no step: it may turn into a hang that does.
    let _ = writeln!(r, "\n== steps, if any (unix time) ==");
    r
}

/// Only plain characters, and no more than [`CONSOLE_TAIL`] of them however much the escapes add.
fn safe_tail(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\t' | ' '..='~' => safe.push(c),
            c => safe.extend(c.escape_unicode()),
        }
    }
    let cut = safe.len().saturating_sub(CONSOLE_TAIL as usize);
    safe.split_off(cut)
}

/// Never over another one: a project's VMs may hang in the same second.
fn store(dir: &Path, text: &str, unix: u64) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let mut name = unix;
    let (path, mut file) = loop {
        let path = dir.join(format!("{KIND}{name}.txt"));
        match std::fs::File::create_new(&path) {
            Ok(f) => break (path, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && name < unix + 100 => {
                name += 1
            }
            Err(e) => return Err(e),
        }
    };
    let written = file.write_all(text.as_bytes());
    if written.is_err() {
        let _ = std::fs::remove_file(&path);
    }
    prune(dir, KIND);
    written.map(|()| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_watchdog::diagnostics::KEEP_REPORTS;

    #[test]
    fn a_console_can_neither_steer_a_terminal_nor_grow() {
        assert_eq!(safe_tail("a\tb\n"), "a\tb\n");
        assert_eq!(safe_tail("\x1b[2J\u{202e}é"), "\\u{1b}[2J\\u{202e}\\u{e9}");
        assert_eq!(safe_tail(""), "");
        let grown = safe_tail(&"\u{202e}".repeat(CONSOLE_TAIL as usize / 3));
        assert_eq!(grown.len(), CONSOLE_TAIL as usize);
    }

    #[test]
    fn a_project_keeps_ten_and_the_watchdogs_stay() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("diagnostics/shop");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("agent-hang-1.txt"), "").unwrap();
        for n in 0..KEEP_REPORTS as u64 + 5 {
            store(&dir, &format!("{n}"), 100 + n).unwrap();
        }
        let names = || -> Vec<String> {
            let dir = std::fs::read_dir(&dir).unwrap();
            dir.map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        };
        assert_eq!(names().len(), KEEP_REPORTS + 1);
        assert!(names().contains(&"agent-hang-1.txt".into()));
        assert!(!names().contains(&"disk-hang-104.txt".into()));
        // In the same second.
        let again = store(&dir, "again", 114).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("disk-hang-114.txt")).unwrap(),
            "14"
        );
        assert_eq!(std::fs::read_to_string(again).unwrap(), "again");
        assert_eq!(names().len(), KEEP_REPORTS + 1);
    }
}

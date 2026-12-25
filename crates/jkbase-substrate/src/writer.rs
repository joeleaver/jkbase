//! The process that writes a disk: that it still is the one we knew, and that it has the disk open.

use std::fs::Metadata;
use std::os::unix::fs::{FileTypeExt, MetadataExt};

/// Process start time (jiffies since boot) from field 22 of `/proc/<pid>/stat`, or
/// `None` if the process is gone / the stat line is unparseable. Used to detect PID
/// reuse: a recycled PID gets a different start time. The `comm` field (field 2) is
/// parenthesised and may itself contain spaces and `)`, so split the tail AFTER the
/// last `)` — there, field 22 is index 19 (field 3 `state` is index 0).
pub(crate) fn process_starttime(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse().ok()
}

/// Whether `pid` has `target` (`/dev/loopN`) open. By the device, not by the name of what is open: a
/// jailed Firecracker opens a node of its own, `/drives/...` in its chroot. Used by `adopt_writer`
/// to PROVE that a survivor is the live writer before the holder is pinned to it, so that a stale or
/// forged `loop_dev` is never fenced as one. Fails closed: what can't be read isn't held.
pub(crate) fn pid_holds(pid: u32, target: &str) -> bool {
    let Ok(target) = std::fs::metadata(target) else {
        return false;
    };
    let Ok(open) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    // These links lead to the open file itself, wherever its name is.
    open.flatten()
        .any(|fd| std::fs::metadata(fd.path()).is_ok_and(|fd| same(&fd, &target)))
}

/// A device is the same by its number, whichever node leads to it.
fn same(a: &Metadata, b: &Metadata) -> bool {
    match (
        a.file_type().is_block_device(),
        b.file_type().is_block_device(),
    ) {
        (true, true) => a.rdev() == b.rdev(),
        (false, false) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Liveness with PID-reuse resistance. With a known `expected_starttime` the process
/// counts as alive only if its current start time still matches (same incarnation).
/// `expected_starttime == 0` is a legacy holder with no recorded start time: fall
/// back to the conservative PID-only check (`/proc/<pid>` exists iff the process does).
pub(crate) fn process_alive_with_identity(pid: u32, expected_starttime: u64) -> bool {
    match process_starttime(pid) {
        Some(st) if expected_starttime != 0 => st == expected_starttime,
        Some(_) => true, // legacy holder (unknown start time): PID exists ⇒ alive
        None => false,   // process gone (or /proc unreadable) ⇒ not alive
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_starttime_reads_self_and_handles_dead() {
        assert!(process_starttime(std::process::id()).is_some_and(|st| st > 0)); // ourselves
        assert_eq!(process_starttime(0), None); // /proc/0 never exists
        assert_eq!(process_starttime(4_000_000_000), None); // implausible PID
    }

    #[test]
    fn liveness_detects_pid_reuse() {
        let me = std::process::id();
        let st = process_starttime(me).unwrap();
        // Same PID + matching start time ⇒ same incarnation ⇒ alive.
        assert!(process_alive_with_identity(me, st));
        // Same PID, DIFFERENT start time ⇒ the PID was recycled ⇒ NOT the prior writer.
        assert!(!process_alive_with_identity(me, st.wrapping_add(1)));
        // Legacy holder (start time 0/UNKNOWN) ⇒ PID-only fallback.
        assert!(process_alive_with_identity(me, 0));
        assert!(!process_alive_with_identity(4_000_000_000, 0));
    }

    #[test]
    fn what_a_process_holds_is_found_by_any_name() {
        let dir = tempfile::tempdir().unwrap();
        let [disk, other, node] = ["disk", "other", "node"].map(|n| dir.path().join(n));
        std::fs::write(&disk, "").unwrap();
        std::fs::write(&other, "").unwrap();
        // As in a jail: opened by a name of its own.
        std::fs::hard_link(&disk, &node).unwrap();
        let held = std::fs::File::open(&node).unwrap();
        let me = std::process::id();
        let holds = |path: &std::path::Path| pid_holds(me, path.to_str().unwrap());
        assert!(holds(&disk) && holds(&node));
        assert!(!holds(&other));
        assert!(!pid_holds(me, "/dev/loop-does-not-exist-99999"));
        assert!(!pid_holds(4_000_000_000, disk.to_str().unwrap()));
        drop(held);
        assert!(!holds(&disk));
    }
}

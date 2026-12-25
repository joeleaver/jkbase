//! The backup job, and the thread that checks local database backups, yield the machine to
//! tenants: such a thread runs at nice 19 and in the idle I/O class, set on the thread itself
//! before its runtime starts. Linux keeps both per thread
//! and a new thread inherits them from the one that spawns it, so the blocking-pool threads
//! that seal and compress (spawned from this runtime's thread) are low priority too, while
//! the rest of the server is untouched.
//!
//! That alone doesn't keep a steady read out of tenants' way, as a disk is busy with what it was
//! already given. So each also reads at a set rate: the job's is `read_limit_mb_per_s`
//! ([`super::config`]), the check's its own.

use std::io;

/// `IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT` (linux/ioprio.h): served only when the disk is
/// otherwise idle.
const IOPRIO_IDLE: libc::c_int = 3 << 13;
const IOPRIO_WHO_PROCESS: libc::c_int = 1;
const LOWEST_NICE: libc::c_int = 19;

/// Lower the calling thread's CPU and I/O priority as far as they go.
pub(crate) fn lower_this_thread() -> io::Result<()> {
    // SAFETY: plain syscalls on the calling thread's own id, no pointers.
    unsafe {
        let tid = libc::gettid();
        if libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, LOWEST_NICE) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, tid, IOPRIO_IDLE) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn this_thread() -> (libc::c_int, libc::c_long) {
    // SAFETY: as above.
    unsafe {
        let tid = libc::gettid();
        let nice = libc::getpriority(libc::PRIO_PROCESS, tid as libc::id_t);
        let io = libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, tid);
        (nice, io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_thread_and_what_it_spawns_run_at_the_lowest_priority() {
        let main_before = this_thread();
        let (own, spawned) = std::thread::spawn(|| {
            lower_this_thread().unwrap();
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let spawned = rt
                .block_on(async { tokio::task::spawn_blocking(this_thread).await })
                .unwrap();
            (this_thread(), spawned)
        })
        .join()
        .unwrap();
        assert_eq!(own, (LOWEST_NICE, IOPRIO_IDLE as libc::c_long));
        assert_eq!(spawned, own, "blocking-pool threads inherit it");
        assert_eq!(
            this_thread(),
            main_before,
            "the rest of the process is untouched"
        );
    }
}

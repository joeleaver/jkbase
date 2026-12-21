//! Idle disk priority for the mover's own reads (design: "The mover and cache run at idle disk
//! priority"). On prod's spinning disks a bulk read queued ahead of a tenant's read held it for
//! seconds (2026-12-14). The mover is never urgent.
//!
//! `ioprio_set(IOPRIO_WHO_PROCESS, 0, IDLE)` sets the CALLING THREAD's priority, so a guard is
//! taken on the blocking thread that does the reading and restores the old priority when it
//! drops: blocking-pool threads are reused, and the next task on one must not inherit idle.
//!
//! Limits, known: the scheduler honours classes only under BFQ (mq-deadline ignores them), and
//! writes go through the page cache, where writeback isn't charged to the writer's class. The
//! segment read is the part that matters, and it is covered. Best effort: a refusal is logged
//! once per thread and the work goes on at normal priority.

const IOPRIO_WHO_PROCESS: libc::c_long = 1;
const IOPRIO_CLASS_SHIFT: libc::c_long = 13;
const IOPRIO_CLASS_IDLE: libc::c_long = 3;

/// This thread at idle I/O priority until dropped.
pub(crate) struct IdleIo {
    previous: Option<libc::c_long>,
}

impl IdleIo {
    pub(crate) fn enter() -> Self {
        // SAFETY: plain syscalls on the calling thread; no memory is passed.
        let previous = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, 0) };
        if previous < 0 {
            tracing::debug!("ioprio_get failed; the mover reads at normal priority");
            return Self { previous: None };
        }
        let idle = IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT;
        // SAFETY: as above.
        let r = unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, idle) };
        if r < 0 {
            tracing::debug!("ioprio_set(idle) refused; the mover reads at normal priority");
            return Self { previous: None };
        }
        Self {
            previous: Some(previous),
        }
    }
}

impl Drop for IdleIo {
    fn drop(&mut self) {
        if let Some(p) = self.previous {
            // SAFETY: as above. Restoring a value this thread had can't be refused for lack
            // of privilege (lowering back to it is what any thread may do).
            unsafe { libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, p) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn current() -> libc::c_long {
        unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, 0) }
    }

    #[test]
    fn idle_while_held_and_restored_after() {
        let before = current();
        {
            let g = IdleIo::enter();
            if g.previous.is_some() {
                assert_eq!(current() >> IOPRIO_CLASS_SHIFT, IOPRIO_CLASS_IDLE);
            }
        }
        assert_eq!(current(), before);
    }
}

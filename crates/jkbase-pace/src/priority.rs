//! A thread's CPU and I/O priority: background work yields the machine to tenants, but not while
//! they wait for it.
//!
//! The backup job and the thread that checks local database backups run at nice 19 and in the idle
//! I/O class ([`lower_this_thread`]), set on the thread itself before its runtime starts. Linux
//! keeps both per thread and a new thread inherits them from the one that spawns it, so the
//! blocking-pool threads that seal and compress (spawned from this runtime's thread) are low
//! priority too, while the rest of the server is untouched.
//!
//! That alone doesn't keep a steady read out of tenants' way, as a disk is busy with what it was
//! already given. So each also reads at a set rate ([`crate::ReadLimit`]).
//!
//! **Never lowest while others wait.** mq-deadline serves an idle request only when no other is
//! queued or in flight, or once it is 10 s old (`prio_aging_expire`). A commit made so holds its
//! store's one writer lock all that time, and a wake or an upload waits for the lock: it is as slow
//! as the least urgent work there is. Whatever runs under something others wait for runs under
//! [`Normal`]. The stores take it themselves, so whoever calls them needn't know.

use std::io;
use std::marker::PhantomData;
use std::ops::Deref;

// linux/ioprio.h: class << IOPRIO_CLASS_SHIFT | level.
const CLASS_SHIFT: libc::c_int = 13;
const CLASS_IDLE: libc::c_int = 3;
/// Served only when the disk is otherwise idle.
const IDLE: libc::c_int = CLASS_IDLE << CLASS_SHIFT;
/// Best effort, level 4: what a thread at nice 0 has that never set any. Named rather than cleared,
/// as an unset one follows the nice value, which may have to stay.
const BEST_EFFORT: libc::c_int = 2 << CLASS_SHIFT | 4;
const WHO_PROCESS: libc::c_int = 1;
const LOWEST_NICE: libc::c_int = 19;

fn nice_of(tid: libc::pid_t) -> libc::c_int {
    // SAFETY: a plain syscall, no pointers. It can't fail for a thread of ours that lives.
    unsafe { libc::getpriority(libc::PRIO_PROCESS, tid as libc::id_t) }
}

fn set_nice(nice: libc::c_int) -> io::Result<()> {
    // SAFETY: a plain syscall on the calling thread's own id, no pointers.
    match unsafe { libc::setpriority(libc::PRIO_PROCESS, libc::gettid() as libc::id_t, nice) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// 0, no class of its own, if the kernel doesn't say.
fn io_priority() -> libc::c_int {
    // SAFETY: a plain syscall on the calling thread (0), no pointers.
    let got = unsafe { libc::syscall(libc::SYS_ioprio_get, WHO_PROCESS, 0) };
    got.max(0) as libc::c_int
}

fn set_io_priority(prio: libc::c_int) -> io::Result<()> {
    // SAFETY: as above.
    match unsafe { libc::syscall(libc::SYS_ioprio_set, WHO_PROCESS, 0, prio) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Lower the calling thread's CPU and I/O priority as far as they go, for good.
pub fn lower_this_thread() -> io::Result<()> {
    set_nice(LOWEST_NICE)?;
    idle_io_for_this_thread()
}

/// Put the calling thread, and what it spawns from now on, in the idle I/O class, for good.
pub fn idle_io_for_this_thread() -> io::Result<()> {
    set_io_priority(IDLE)
}

/// Whether the calling thread is in the idle I/O class.
pub fn io_is_idle() -> bool {
    io_priority() >> CLASS_SHIFT == CLASS_IDLE
}

/// What the calling thread's nice value is above the process's own (its main thread's), if it is.
fn lowered_nice() -> Option<(libc::c_int, libc::c_int)> {
    // SAFETY: a plain syscall, no pointers.
    let normal = nice_of(unsafe { libc::getpid() });
    let own = nice_of(0);
    (own > normal).then_some((own, normal))
}

/// Whether the calling thread is below the server's normal priority.
pub fn is_lowered() -> bool {
    io_is_idle() || lowered_nice().is_some()
}

/// The calling thread at the server's normal priority until dropped, on every way out, a panic's
/// included; then as it was. Nothing at all on a thread that isn't lowered, or inside another.
///
/// Leaving the idle class takes no privilege. A lower nice value takes `CAP_SYS_NICE`, which the
/// server has as root; refused, the thread keeps its nice value and the work goes on.
///
/// It is the thread's, not a task's: never hold it over an `.await`, where others' work would run
/// on the thread (clippy refuses it: `clippy.toml`). It can't be sent to another thread.
#[must_use = "it ends when dropped"]
pub struct Normal {
    nice: Option<libc::c_int>,
    io: Option<libc::c_int>,
    _this_thread: PhantomData<*const ()>,
}

impl Normal {
    pub fn enter() -> Self {
        let io = io_priority();
        let io =
            (io >> CLASS_SHIFT == CLASS_IDLE && set_io_priority(BEST_EFFORT).is_ok()).then_some(io);
        let nice = lowered_nice()
            .filter(|(_, normal)| set_nice(*normal).is_ok())
            .map(|(own, _)| own);
        Self {
            nice,
            io,
            _this_thread: PhantomData,
        }
    }
}

impl Drop for Normal {
    fn drop(&mut self) {
        // Any thread may lower itself: neither is refused.
        if let Some(nice) = self.nice {
            let _ = set_nice(nice);
        }
        if let Some(io) = self.io {
            let _ = set_io_priority(io);
        }
    }
}

/// A `T` whose drop runs at [`Normal`] priority, whoever drops it last: closing a store writes,
/// syncs, and only then lets go of its file, which the next to open it waits for.
pub struct DropAtNormal<T>(Option<T>);

impl<T> DropAtNormal<T> {
    pub fn new(of: T) -> Self {
        Self(Some(of))
    }
}

impl<T> Deref for DropAtNormal<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().expect("taken only by drop")
    }
}

impl<T> Drop for DropAtNormal<T> {
    fn drop(&mut self) {
        let _normal = Normal::enter();
        drop(self.0.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn this_thread() -> (libc::c_int, libc::c_int) {
        (nice_of(0), io_priority())
    }

    const LOWEST: (libc::c_int, libc::c_int) = (LOWEST_NICE, IDLE);

    /// On a thread of its own, lowered.
    fn lowered<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let run = move || {
            lower_this_thread().unwrap();
            assert_eq!(this_thread(), LOWEST);
            f()
        };
        std::thread::spawn(run).join().unwrap()
    }

    /// At normal priority, but for a nice value this test may not be allowed to raise.
    fn assert_normal() {
        assert_eq!(io_priority(), BEST_EFFORT);
        if let Some((_, normal)) = lowered_nice() {
            set_nice(normal).expect_err("it may be raised and wasn't");
        }
    }

    #[test]
    fn the_thread_and_what_it_spawns_run_at_the_lowest_priority() {
        let before = this_thread();
        let spawned = lowered(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(async { tokio::task::spawn_blocking(this_thread).await })
                .unwrap()
        });
        assert_eq!(spawned, LOWEST, "blocking-pool threads inherit it");
        assert_eq!(
            this_thread(),
            before,
            "the rest of the process is untouched"
        );
    }

    #[test]
    fn normal_while_held_and_as_before_after() {
        lowered(|| {
            assert!(is_lowered());
            {
                let _outer = Normal::enter();
                assert_normal();
                drop(Normal::enter());
                assert_normal(); // the inner one's end isn't the outer's
            }
            assert_eq!(this_thread(), LOWEST);
            let failed = || -> io::Result<()> {
                let _normal = Normal::enter();
                Err(io::Error::other("early"))
            };
            failed().unwrap_err();
            assert_eq!(this_thread(), LOWEST, "after an error");
            let panicked = catch_unwind(|| {
                let _normal = Normal::enter();
                panic!("in the section");
            });
            assert!(panicked.is_err());
            assert_eq!(this_thread(), LOWEST, "after a panic");
        });
    }

    #[test]
    fn a_thread_at_normal_priority_is_left_alone() {
        let before = this_thread();
        assert!(!is_lowered());
        {
            let _normal = Normal::enter();
            assert_eq!(this_thread(), before);
        }
        assert_eq!(this_thread(), before);
    }

    struct Seen<'a>(&'a mut Option<bool>);

    impl Drop for Seen<'_> {
        fn drop(&mut self) {
            *self.0 = Some(io_is_idle());
            if std::thread::panicking() {
                return;
            }
            panic!("in the drop");
        }
    }

    #[test]
    fn dropped_at_normal_priority() {
        lowered(|| {
            let mut idle = None;
            let held = DropAtNormal::new(Seen(&mut idle));
            assert!(catch_unwind(AssertUnwindSafe(|| drop(held))).is_err());
            assert_eq!(idle, Some(false));
            assert_eq!(this_thread(), LOWEST);
        });
    }
}

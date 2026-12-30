//! What the compressing process gives up before it reads a tenant's file. A flaw in a compressor
//! then gains its finder a process that can write one copy of their own file.
//!
//! - every descriptor but stdin, stdout and stderr;
//! - root, for a user nothing else runs as, and the host's network and IPC (needs root; without it,
//!   in tests, there are no privileges to give up);
//! - memory, CPU time and size of output beyond set limits;
//! - every system call but reading and writing what is open, memory, and ending: no opening, no
//!   sockets, no processes. Any other kills it.
//!
//! Any step failing ends the process: it never works unconfined.

use std::io;

/// Runs nothing else: builds have 100000, mail VMs 200002 and up.
const UID: libc::uid_t = 190_000;
/// The program itself is mapped too. Brotli with its largest window takes about 200 MiB.
const MEMORY: libc::rlim_t = 1 << 30;
/// Longest one run may compute. The largest file takes a fraction of it.
pub(super) const CPU_SECS: libc::rlim_t = 300;

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn limit(
    what: libc::__rlimit_resource_t,
    soft: libc::rlim_t,
    hard: libc::rlim_t,
) -> io::Result<()> {
    let rl = libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    };
    // SAFETY: a plain syscall reading a live struct.
    check(unsafe { libc::setrlimit(what, &rl) })
}

/// For the calling process, which must have one thread.
pub(super) fn enter() -> io::Result<()> {
    // SAFETY: plain syscalls on this process alone; the pointers are null with length 0.
    unsafe {
        check(libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) as libc::c_int)?;
        check(libc::setpriority(libc::PRIO_PROCESS, 0, 19))?;
        if libc::geteuid() == 0 {
            check(libc::unshare(libc::CLONE_NEWNET | libc::CLONE_NEWIPC))?;
            check(libc::setgroups(0, std::ptr::null()))?;
            check(libc::setresgid(UID, UID, UID))?;
            check(libc::setresuid(UID, UID, UID))?;
        }
        // After the change of user, which clears both.
        check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
        check(libc::prctl(libc::PR_SET_DUMPABLE, 0))?;
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
    }
    // (The size of the output is the parent's to limit: it knows the file's.)
    limit(libc::RLIMIT_AS, MEMORY, MEMORY)?;
    limit(libc::RLIMIT_CPU, CPU_SECS, CPU_SECS + 5)?;
    limit(libc::RLIMIT_CORE, 0, 0)?;
    only_these_calls()
}

#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xC000_00B7;

/// What reading, compressing, writing and ending take, a panic's or an abort's end included.
const ALLOWED: &[libc::c_long] = &[
    libc::SYS_read,
    libc::SYS_readv,
    libc::SYS_write,
    libc::SYS_writev,
    libc::SYS_lseek,
    libc::SYS_fstat,
    libc::SYS_statx,
    libc::SYS_fcntl,
    libc::SYS_close,
    libc::SYS_mmap,
    libc::SYS_munmap,
    libc::SYS_mremap,
    libc::SYS_mprotect,
    libc::SYS_madvise,
    libc::SYS_brk,
    libc::SYS_futex,
    libc::SYS_getrandom,
    libc::SYS_clock_gettime,
    libc::SYS_sched_yield,
    libc::SYS_restart_syscall,
    libc::SYS_rt_sigaction,
    libc::SYS_rt_sigprocmask,
    libc::SYS_rt_sigreturn,
    libc::SYS_sigaltstack,
    libc::SYS_getpid,
    libc::SYS_gettid,
    libc::SYS_exit,
    libc::SYS_exit_group,
];

fn only_these_calls() -> io::Result<()> {
    let op = |code: u32, k: u32, jt: u8, jf: u8| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = |offset| op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset, 0, 0);
    let equal = |k, jt, jf| op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, k, jt, jf);
    let ret = |k| op(libc::BPF_RET | libc::BPF_K, k, 0, 0);
    // `seccomp_data`: the call's number at 0, the architecture at 4.
    let mut filter = vec![
        load(4),
        equal(ARCH, 1, 0),
        ret(libc::SECCOMP_RET_KILL_PROCESS),
        load(0),
    ];
    for &nr in ALLOWED {
        filter.push(equal(nr as u32, 0, 1));
        filter.push(ret(libc::SECCOMP_RET_ALLOW));
    }
    filter.push(ret(libc::SECCOMP_RET_KILL_PROCESS));
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: `program` points at `filter`, alive over the call; the kernel copies it.
    check(unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_ulong,
            &program as *const libc::sock_fprog,
        )
    })
}

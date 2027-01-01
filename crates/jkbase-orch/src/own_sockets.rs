//! **P0-JAIL-6**: a jailed VM's process makes no connections of its own. Its guest's packets go through
//! the TAP, which is a file to the process; the one socket it needs is the one its API listens on.
//!
//! A seccomp filter says so, put on between the fork and the exec of the jailer. It is inherited over
//! both execs and by every thread, and nothing takes one off. So it stands before Firecracker has read
//! a byte of a snapshot, and for its whole life. Firecracker's built-in filters come on top as they
//! are shipped, and of all filters the strictest answer counts: ours can only refuse more, and never
//! has to follow Firecracker's list.
//!
//! What it refuses is answered with `EPERM`, not with death: a call that the jailer or Firecracker could
//! do without must not cost a customer the VM, and the answer gives an attacker nothing. Only a call by
//! another ABI kills. Its numbers mean other calls, and no program of ours has any use for one.
//!
//! By Firecracker 1.15.1's source neither it nor its jailer makes a call from [`REFUSED`] for what we
//! ask of them: that takes a vsock device's or a vhost-user disk's or a page fault handler's socket, or
//! the `Async` disk engine. Opening a TAP is an `open` and `ioctl`s. **Before the release is changed or
//! one of these is used, look again.**
//!
//! The host's firewall has a rule to the same end, by the jails' uids (`vmm_fence` in `jkbase-server`).
//! It doesn't see sockets the kernel makes for itself; here the calls that lead to them are refused.

use anyhow::{Context, Result, ensure};
use libc::{
    BPF_ABS, BPF_ALU, BPF_AND, BPF_JEQ, BPF_JGE, BPF_JMP, BPF_JUMP, BPF_K, BPF_LD, BPF_RET,
    BPF_STMT, BPF_W, c_long, sock_filter,
};
use std::io;
use std::mem::offset_of;
use tokio::process::Command;

/// `AUDIT_ARCH_X86_64`: the only ABI there is a jailer and a Firecracker of ours for.
const X86_64: u32 = 0xc000_003e;
/// Set in the number of each x32 call, which has the same architecture.
const X32: u32 = 0x4000_0000;

/// Refused whatever the arguments are. `socket` is looked at more closely ([`program`]).
const REFUSED: [c_long; 12] = [
    libc::SYS_connect,
    // Its datagram kind could send to any address without a `connect`.
    libc::SYS_socketpair,
    // Does I/O, sockets included, that no filter sees.
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
    // Another process's sockets. None has the uid, unless one that should be gone isn't.
    libc::SYS_ptrace,
    libc::SYS_pidfd_getfd,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    // For a key that isn't there the kernel starts a program of root's, which may ask a name server.
    libc::SYS_request_key,
    libc::SYS_add_key,
    libc::SYS_keyctl,
];

fn load(offset: usize) -> sock_filter {
    op(BPF_LD | BPF_W | BPF_ABS, offset as u32)
}

fn op(code: u32, k: u32) -> sock_filter {
    // SAFETY: it only fills in a struct.
    unsafe { BPF_STMT(code as u16, k) }
}

/// Unless the loaded word is (`BPF_JEQ`) or is at least (`BPF_JGE`) `k`, the next instruction is skipped.
fn next_if(test: u32, k: u32) -> sock_filter {
    // SAFETY: as in `op`.
    unsafe { BPF_JUMP((BPF_JMP | test | BPF_K) as u16, k, 0, 1) }
}

/// The next instruction is skipped if the loaded word is `k`.
fn next_unless(k: u32) -> sock_filter {
    // SAFETY: as in `op`.
    unsafe { BPF_JUMP((BPF_JMP | BPF_JEQ | BPF_K) as u16, k, 1, 0) }
}

/// The low half of a call's argument, all that the kernel takes of an `int` (little-endian).
fn int_arg(n: usize) -> sock_filter {
    load(offset_of!(libc::seccomp_data, args) + 8 * n)
}

fn program() -> Vec<sock_filter> {
    let answer = |a: u32| op(BPF_RET | BPF_K, a);
    let allow = answer(libc::SECCOMP_RET_ALLOW);
    let kill = answer(libc::SECCOMP_RET_KILL_PROCESS);
    let refuse = answer(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
    let mut p = vec![
        load(offset_of!(libc::seccomp_data, arch)),
        next_unless(X86_64),
        kill,
        load(offset_of!(libc::seccomp_data, nr)),
        next_if(BPF_JGE, X32),
        kill,
    ];
    for nr in REFUSED {
        p.extend([next_if(BPF_JEQ, nr as u32), refuse]);
    }
    let flags = (libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK) as u32;
    p.extend([
        next_unless(libc::SYS_socket as u32),
        allow,
        // P0-JAIL-6: an AF_UNIX stream socket is the API's. Without `connect` it can only listen.
        int_arg(0),
        next_unless(libc::AF_UNIX as u32),
        refuse,
        int_arg(1),
        op(BPF_ALU | BPF_AND | BPF_K, !flags),
        next_unless(libc::SOCK_STREAM as u32),
        refuse,
        allow,
    ]);
    p
}

/// Have `cmd`, and whatever it becomes, run behind the filter. Without the filter there is no exec: the
/// spawn fails.
pub(crate) fn refuse_to(cmd: &mut Command) {
    put_on(cmd, program());
}

fn put_on(cmd: &mut Command, program: Vec<sock_filter>) {
    // SAFETY: `install` may run between a fork and an exec, and the program was made before.
    unsafe {
        cmd.pre_exec(move || install(&program));
    }
}

/// Put `program` on the calling thread, for good. Async-signal-safe: two raw calls, no allocation.
fn install(program: &[sock_filter]) -> io::Result<()> {
    let prog = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_ptr().cast_mut(),
    };
    // No exec after this gains a privilege. The jailer needs none: it is root's already, and only
    // gives up. Without it only root could install a filter, and a test isn't root.
    // SAFETY: no memory is involved.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `prog` and what it points to outlive the call, which copies them.
    let r = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &raw const prog,
        )
    };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// That the jailed process `pid`, whose Firecracker may not have put on its own filters yet, has ours.
pub(crate) fn verify(pid: u32) -> Result<()> {
    ensure!(
        more_than_ours(pid)? >= 1,
        "Firecracker runs without the filter that refuses it connections"
    );
    Ok(())
}

/// Whether the jailed process `pid`, whose guest runs, has ours beside Firecracker's own.
pub(crate) fn stands(pid: u32) -> Result<bool> {
    Ok(more_than_ours(pid)? >= 2)
}

/// How many filters `pid`'s first thread has on top of those this server itself runs behind, which it
/// inherited.
fn more_than_ours(pid: u32) -> Result<u32> {
    let of = |who: &str| -> Result<u32> {
        let status = std::fs::read_to_string(format!("/proc/{who}/status"))?;
        filters(&status)
            .with_context(|| format!("the kernel doesn't count {who}'s seccomp filters"))
    };
    Ok(of(&pid.to_string())?.saturating_sub(of("self")?))
}

/// The number of filters by a `/proc/<pid>/status`, none unless they are in force.
fn filters(status: &str) -> Option<u32> {
    let value = |key| status.lines().find_map(|l| l.strip_prefix(key));
    let count = value("Seccomp_filters:")?.trim().parse().ok()?;
    Some(if value("Seccomp:")?.trim() == "2" {
        count
    } else {
        0
    })
}

#[cfg(test)]
#[path = "own_sockets_tests.rs"]
mod tests;

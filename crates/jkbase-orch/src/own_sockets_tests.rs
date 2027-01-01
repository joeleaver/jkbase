//! On a child of the test, as anybody: what the filter refuses, and that what a VM needs goes on.

use super::*;
use std::process::Stdio;

/// A raw call, async-signal-safe: it is made between a fork and the child's end.
type Call = fn() -> c_long;

const STREAM: libc::c_int = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;

fn socket(family: libc::c_int, kind: libc::c_int) -> c_long {
    // SAFETY: no memory is involved.
    unsafe { libc::socket(family, kind, 0).into() }
}

/// An abstract address nobody has; by `n`, as the tests run at once.
fn address(n: u8) -> libc::sockaddr_un {
    // SAFETY: plain data.
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as _;
    // SAFETY: no memory is involved. The process is a child of its own.
    let pid = unsafe { libc::getpid() }.to_ne_bytes();
    for (to, from) in a.sun_path[1..]
        .iter_mut()
        .zip(pid.into_iter().chain([n, 1]))
    {
        *to = from as _;
    }
    a
}

const ADDRESS_LEN: libc::socklen_t = size_of::<libc::sockaddr_un>() as _;

fn listen() -> c_long {
    let (fd, a) = (socket(libc::AF_UNIX, STREAM) as i32, address(1));
    // SAFETY: the address outlives the call.
    unsafe {
        match libc::bind(fd, (&raw const a).cast(), ADDRESS_LEN) {
            0 => libc::listen(fd, 8).into(),
            e => e.into(),
        }
    }
}

fn connect() -> c_long {
    let (fd, a) = (socket(libc::AF_UNIX, STREAM) as i32, address(2));
    // SAFETY: the address outlives the call.
    unsafe { libc::connect(fd, (&raw const a).cast(), ADDRESS_LEN).into() }
}

fn send_to() -> c_long {
    let (fd, a) = (socket(libc::AF_UNIX, STREAM) as i32, address(2));
    // SAFETY: the buffer and the address outlive the call.
    unsafe {
        libc::sendto(
            fd,
            c"x".as_ptr().cast(),
            1,
            0,
            (&raw const a).cast(),
            ADDRESS_LEN,
        ) as _
    }
}

fn pair() -> c_long {
    let mut fds = [0; 2];
    // SAFETY: there is room for two.
    unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM, 0, fds.as_mut_ptr()).into() }
}

/// Each call's errno (0 = it went well) in a child, behind the filter or not; or the signal that ended
/// the child.
fn in_child(filter: bool, calls: &[Call]) -> Result<Vec<i32>, i32> {
    let program = program();
    let mut pipe = [0; 2];
    // SAFETY: there is room for two; between the fork and `_exit` the child makes raw calls only.
    unsafe {
        assert_eq!(libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC), 0);
        let child = libc::fork();
        assert!(child >= 0);
        if child == 0 {
            if filter && install(&program).is_err() {
                libc::_exit(1);
            }
            for call in calls {
                let errno = match call() {
                    -1 => *libc::__errno_location(),
                    _ => 0,
                };
                libc::write(pipe[1], (&raw const errno).cast(), 4);
            }
            libc::_exit(0);
        }
        libc::close(pipe[1]);
        let mut said = Vec::new();
        let mut errno = 0i32;
        while libc::read(pipe[0], (&raw mut errno).cast(), 4) == 4 {
            said.push(errno);
        }
        libc::close(pipe[0]);
        let mut status = 0;
        assert_eq!(libc::waitpid(child, &mut status, 0), child);
        if libc::WIFSIGNALED(status) {
            return Err(libc::WTERMSIG(status));
        }
        assert_eq!(libc::WEXITSTATUS(status), 0, "no filter");
        Ok(said)
    }
}

#[test]
fn no_connection_and_no_other_socket() {
    let calls: [Call; 8] = [
        connect,
        pair,
        || socket(libc::AF_INET, STREAM),
        || socket(libc::AF_INET, libc::SOCK_DGRAM),
        || socket(libc::AF_INET6, STREAM),
        || socket(libc::AF_NETLINK, libc::SOCK_RAW),
        || socket(libc::AF_UNIX, libc::SOCK_DGRAM),
        || socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK),
    ];
    assert_eq!(in_child(true, &calls), Ok(vec![libc::EPERM; calls.len()]));
    let free = in_child(false, &calls).unwrap();
    assert_eq!(free[0], libc::ECONNREFUSED, "nobody listens there");
    assert!(!free.contains(&libc::EPERM), "{free:?}");
}

/// Each number of the list itself, with arguments that do nothing where it isn't refused.
#[test]
fn every_call_of_the_list_is_refused() {
    macro_rules! calls {
        ($($nr:ident)*) => {
            [$((libc::$nr, (|| unsafe { libc::syscall(libc::$nr, -1, 0, 0, 0, 0, 0) }) as Call)),*]
        };
    }
    let calls = calls!(
        SYS_connect SYS_socketpair SYS_io_uring_setup SYS_io_uring_enter SYS_io_uring_register
        SYS_ptrace SYS_pidfd_getfd SYS_process_vm_readv SYS_process_vm_writev SYS_request_key
        SYS_add_key SYS_keyctl
    );
    assert_eq!(calls.map(|(nr, _)| nr), REFUSED);
    let said = in_child(true, &calls.map(|(_, call)| call));
    assert_eq!(said, Ok(vec![libc::EPERM; REFUSED.len()]));
}

#[test]
fn the_api_socket_listens_and_can_send_nowhere() {
    let calls: [Call; 3] = [
        listen,
        || socket(libc::AF_UNIX, STREAM | libc::SOCK_NONBLOCK),
        send_to,
    ];
    assert_eq!(in_child(true, &calls), Ok(vec![0, 0, libc::EOPNOTSUPP]));
}

#[test]
fn a_call_by_another_abi_kills() {
    // SAFETY: both ask for the process's id.
    let x32: Call = || unsafe { libc::syscall(c_long::from(X32) | libc::SYS_getpid) };
    let i386: Call = || {
        let r: i32;
        // SAFETY: as above; the kernel changes no register but eax and, on some, r8 to r11.
        unsafe {
            std::arch::asm!("int 0x80", inout("eax") 20 => r, out("r8") _, out("r9") _,
                out("r10") _, out("r11") _);
        }
        r.into()
    };
    for call in [x32, i386] {
        assert_eq!(in_child(true, &[call]), Err(libc::SIGSYS));
    }
}

fn sleep() -> Command {
    let mut cmd = Command::new("sleep");
    cmd.arg("600").stdin(Stdio::null()).kill_on_drop(true);
    cmd
}

/// The spawn returns after the exec, so this is what the jailer and what it execs have.
#[tokio::test]
async fn it_stays_over_an_exec_and_is_told_from_none() {
    let mut behind = sleep();
    refuse_to(&mut behind);
    let (behind, free) = (behind.spawn().unwrap(), sleep().spawn().unwrap());
    verify(behind.id().unwrap()).unwrap();
    assert!(!stands(behind.id().unwrap()).unwrap(), "no Firecracker's");
    let refused = verify(free.id().unwrap()).unwrap_err();
    assert!(refused.to_string().contains("without the filter"));

    let mut both = sleep();
    refuse_to(&mut both);
    refuse_to(&mut both);
    let both = both.spawn().unwrap();
    assert!(stands(both.id().unwrap()).unwrap());
}

#[tokio::test]
async fn without_the_filter_nothing_is_started() {
    let dir = tempfile::tempdir().unwrap();
    let made = dir.path().join("made");
    let mut cmd = Command::new("touch");
    cmd.arg(&made);
    // A program without an end, which the kernel doesn't take.
    put_on(&mut cmd, vec![load(0)]);
    let refused = cmd.spawn().unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EINVAL));
    assert!(!made.exists());
}

#[test]
fn only_filters_in_force_count() {
    let status = |mode, n| format!("NoNewPrivs:\t1\nSeccomp:\t{mode}\nSeccomp_filters:\t{n}\n");
    assert_eq!(filters(&status(2, 3)), Some(3));
    assert_eq!(filters(&status(0, 0)), Some(0));
    assert_eq!(filters(&status(1, 3)), Some(0));
    assert_eq!(filters("Seccomp:\t2\n"), None, "not told, so not proven");
}

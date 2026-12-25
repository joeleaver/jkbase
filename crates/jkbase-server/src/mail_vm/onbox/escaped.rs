//! What a VMM that escaped its seccomp filter would do to its disk's loop device, done for it.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;

/// The major number of loop devices.
const LOOP: u32 = 7;
const LOOP_CLR_FD: libc::Ioctl = 0x4C01;

/// The descriptors `pid` has of loop devices.
pub(super) fn loop_fds(pid: u32) -> Vec<i32> {
    let fds = std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap();
    fds.flatten()
        .filter(|fd| {
            // Follows the link, also out of a chroot. One closed meanwhile is none.
            let device = std::fs::metadata(fd.path()).map(|m| m.rdev());
            device.is_ok_and(|d| libc::major(d) == LOOP)
        })
        .map(|fd| fd.file_name().to_str().unwrap().parse().unwrap())
        .collect()
}

/// Ask the kernel to unbind its disk through the VMM's own descriptor: the same open file, not one
/// more beside it, which alone would put the unbinding off.
pub(super) fn unbind_own_disk(vmm: u32) {
    let fds = loop_fds(vmm);
    assert_eq!(fds.len(), 1, "the VMM's loops");
    // SAFETY: plain system calls; each descriptor is checked before it is owned.
    let own = |fd: i64| unsafe {
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        OwnedFd::from_raw_fd(fd as i32)
    };
    let vmm = own(unsafe { libc::syscall(libc::SYS_pidfd_open, vmm, 0) });
    let its = own(unsafe { libc::syscall(libc::SYS_pidfd_getfd, vmm.as_raw_fd(), fds[0], 0) });
    let asked = unsafe { libc::ioctl(its.as_raw_fd(), LOOP_CLR_FD) };
    println!("LOOP_CLR_FD by the VMM: {asked}");
}

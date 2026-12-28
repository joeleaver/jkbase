//! The root a tenant's program has in its VM, made again in the check VM: its layers over each
//! other, and room of the check's own on top.

use crate::mount;
use anyhow::Result;
use jkbase_common::copy_check::{DEV_BASE, DEV_ENGINE};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

pub fn build(scratch: &Path) -> Result<()> {
    loopback_up()?;
    mount(DEV_BASE, "/base", "erofs", libc::MS_RDONLY, "")?;
    mount(DEV_ENGINE, "/engine", "erofs", libc::MS_RDONLY, "")?;
    for d in ["upper", "work"] {
        std::fs::create_dir_all(scratch.join(d))?;
    }
    let s = scratch.display();
    let layers = format!("lowerdir=/engine:/base,upperdir={s}/upper,workdir={s}/work");
    mount("overlay", "/root", "overlay", 0, &layers)?;
    std::fs::create_dir_all("/root/tmp")?;
    bind(Path::new("/dev"), "dev")?;
    bind(Path::new("/proc"), "proc")
}

/// Show `from` in there as `/<at>`.
pub fn bind(from: &Path, at: &str) -> Result<()> {
    let to = Path::new("/root").join(at);
    std::fs::create_dir_all(&to)?;
    let (from, to) = (from.display().to_string(), to.display().to_string());
    mount(&from, &to, "", libc::MS_BIND, "")
}

/// Have `cmd` run in there.
pub fn enter(cmd: &mut Command) {
    // SAFETY: chroot and chdir only, both async-signal-safe, on static strings.
    unsafe {
        cmd.pre_exec(|| {
            if libc::chroot(c"/root".as_ptr()) != 0 || libc::chdir(c"/".as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Bring `lo` up; there is no other interface.
fn loopback_up() -> Result<()> {
    // SAFETY: a zeroed ifreq is valid; the descriptor is ours and closed here.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        anyhow::ensure!(fd >= 0, "no socket: {}", std::io::Error::last_os_error());
        let mut r: libc::ifreq = std::mem::zeroed();
        r.ifr_name[0] = b'l' as libc::c_char;
        r.ifr_name[1] = b'o' as libc::c_char;
        r.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
        let done = libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &r);
        let e = std::io::Error::last_os_error();
        libc::close(fd);
        anyhow::ensure!(done == 0, "no loopback: {e}");
    }
    Ok(())
}

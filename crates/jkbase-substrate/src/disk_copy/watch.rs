//! Sees every end of a writer's open of the image. A loop holds the image open for writing, so one
//! that came and went between two looks at the kernel's loops shows here.

use crate::{Result, SubstrateError};
use std::ffi::CString;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Mutex;

pub(super) struct Watch(Mutex<File>);

impl Watch {
    /// Watches the open file itself, whatever its path leads to later.
    pub(super) fn new(img: &File) -> Result<Self> {
        // SAFETY: no memory is passed; a descriptor returned is ours alone.
        let inotify = unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            File::from_raw_fd(fd)
        };
        let path = CString::new(format!("/proc/self/fd/{}", img.as_raw_fd())).unwrap();
        // SAFETY: both descriptors are open and the path is a C string.
        let rc = unsafe {
            libc::inotify_add_watch(inotify.as_raw_fd(), path.as_ptr(), libc::IN_CLOSE_WRITE)
        };
        if rc < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(Mutex::new(inotify)))
    }

    /// How many writers have closed the image since the last call. An error if the kernel says it
    /// lost count or no longer watches. Like events that wait together are merged into one, so more
    /// than none is all a number says.
    pub(super) fn closed(&self) -> Result<usize> {
        const HEAD: usize = std::mem::size_of::<libc::inotify_event>();
        let mut inotify = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut buf = [0u8; 4096];
        let mut seen = 0;
        loop {
            let n = match inotify.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(seen),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            let mut at = 0;
            while at + HEAD <= n {
                // SAFETY: the kernel writes whole events, and the bounds were just checked.
                let e: libc::inotify_event = unsafe {
                    buf.as_ptr()
                        .add(at)
                        .cast::<libc::inotify_event>()
                        .read_unaligned()
                };
                if e.mask & libc::IN_CLOSE_WRITE == 0 {
                    return Err(SubstrateError::Backend(format!(
                        "the watch on the image ended ({:#x})",
                        e.mask
                    )));
                }
                seen += 1;
                at += HEAD + e.len as usize;
            }
        }
    }
}

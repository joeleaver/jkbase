//! Unix-socket addressing that is independent of the socket's path length.
//!
//! `sockaddr_un.sun_path` holds 108 bytes (NUL included), so `connect(2)` on a long absolute
//! path fails with `ENAMETOOLONG` no matter how short each component is. The jailer puts the
//! Firecracker API socket at `<chroot_base>/<exec_basename>/<vm_id>/root/run/firecracker.socket`,
//! and a deep data dir (a checkout under `$HOME/dev/...`) blows that budget for every build VM.
//! Firecracker itself is unaffected — it binds the chroot-relative `run/firecracker.socket` —
//! so only the HOST side of the connection needs a short name for the same inode.
//!
//! [`UdsAddr`] gives one: when the path is too long it opens the socket's parent directory and
//! names the socket through `/proc/self/fd/<dirfd>/<file>`. The kernel resolves that magic link
//! to the already-open directory, so the name the kernel sees is ~40 bytes whatever the real
//! depth, and the directory fd pins the exact directory that was opened (a concurrent rename of
//! a path component can't redirect the connect elsewhere).

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// `sizeof(sockaddr_un.sun_path)` on Linux; a usable path is at most `SUN_PATH_MAX - 1` bytes
/// (the kernel needs room for the terminating NUL).
pub const SUN_PATH_MAX: usize = 108;

/// A Unix-socket path that fits in `sun_path`, plus whatever must stay open for it to resolve.
/// Hold it for the duration of the `connect`/`bind` call; the socket outlives it.
#[derive(Debug)]
pub struct UdsAddr {
    path: PathBuf,
    /// The opened parent directory when `path` goes through `/proc/self/fd`; `None` when the
    /// original path already fits. Dropping it closes the fd, so it must outlive the syscall.
    _dir: Option<File>,
}

impl UdsAddr {
    /// Resolve `socket` to a name `connect(2)`/`bind(2)` will accept. A path that already fits is
    /// returned unchanged (no fd, no `/proc` dependency); a longer one is re-rooted at an opened
    /// fd of its parent directory. Fails only if the parent can't be opened, or if even the
    /// re-rooted name doesn't fit (a socket FILE name over ~70 bytes — never ours).
    pub fn resolve(socket: &Path) -> io::Result<Self> {
        if fits(socket) {
            return Ok(Self {
                path: socket.to_owned(),
                _dir: None,
            });
        }
        let (Some(parent), Some(name)) = (socket.parent(), socket.file_name()) else {
            return Err(too_long(socket));
        };
        // `File::open` on a directory is an O_RDONLY|O_CLOEXEC open: enough to resolve paths
        // through, and the fd is never inherited by a spawned Firecracker/jailer.
        let dir = File::open(parent)?;
        if !dir.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("socket parent {} is not a directory", parent.display()),
            ));
        }
        let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name);
        if !fits(&path) {
            return Err(too_long(socket));
        }
        Ok(Self {
            path,
            _dir: Some(dir),
        })
    }

    /// The name to hand to `connect`/`bind` while `self` is alive.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the name goes through an opened directory fd (the original path was too long).
    pub fn is_rerooted(&self) -> bool {
        self._dir.is_some()
    }
}

fn fits(p: &Path) -> bool {
    p.as_os_str().len() < SUN_PATH_MAX
}

fn too_long(p: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "unix socket path {} is {} bytes and can't be shortened below sun_path's {SUN_PATH_MAX}",
            p.display(),
            p.as_os_str().len()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    /// A directory whose socket path is well over `sun_path`.
    fn deep_dir(root: &Path) -> PathBuf {
        let mut d = root.to_path_buf();
        while d.as_os_str().len() < 2 * SUN_PATH_MAX {
            d.push("a-fairly-long-path-component");
        }
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jkb-uds-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn short_path_is_returned_unchanged() {
        let p = Path::new("/run/x/firecracker.socket");
        let a = UdsAddr::resolve(p).unwrap();
        assert_eq!(a.path(), p);
        assert!(!a.is_rerooted());
    }

    /// The failure this module exists for: a plain connect to a long path is refused by the
    /// kernel, while the re-rooted name reaches the same listener and carries bytes both ways.
    #[test]
    fn long_path_connects_through_the_parent_fd() {
        let root = scratch("long");
        let sock = deep_dir(&root).join("firecracker.socket");
        assert!(sock.as_os_str().len() >= SUN_PATH_MAX);

        let bind_addr = UdsAddr::resolve(&sock).unwrap();
        assert!(bind_addr.is_rerooted());
        let listener = UnixListener::bind(bind_addr.path()).unwrap();
        drop(bind_addr);
        assert!(sock.exists(), "the socket inode lives at the real (long) path");

        assert!(
            UnixStream::connect(&sock).is_err(),
            "a direct connect to an over-long path must fail, or this test proves nothing"
        );

        let addr = UdsAddr::resolve(&sock).unwrap();
        let mut client = UnixStream::connect(addr.path()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        client.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        server.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_parent_is_an_error_not_a_panic() {
        let root = scratch("missing");
        let mut p = root.clone();
        while p.as_os_str().len() < 2 * SUN_PATH_MAX {
            p.push("does-not-exist-anywhere");
        }
        let err = UdsAddr::resolve(&p.join("s.sock")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let _ = std::fs::remove_dir_all(&root);
    }
}

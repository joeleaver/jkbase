//! Reading a build VM's output drive **without mounting it** (threat-model P0-3).
//!
//! The output image is an ext4 filesystem written by untrusted, attacker-
//! controlled guest code. The host kernel must NEVER mount or parse it — a
//! hostile ext4 is an attack surface against the in-kernel fs driver. We instead
//! read individual, *known-named* files out of the image with
//! `debugfs -R "dump <src> <dest>"`: a userspace ext2/3/4 reader that never
//! invokes the host kernel filesystem driver, and writes only to host paths
//! **we** choose (never a guest-controlled path), so a hostile image cannot
//! traverse out of the destination directory. This is the sanctioned reader for
//! the move-out raw output image produced by [`crate::build_vm`].
//!
//! Unlike `mount`/`losetup`/`e2fsck` (which [`crate::build_vm::BuildVm::teardown`]
//! forbids), `debugfs` in `-R` mode is read-only and parses in userspace. The
//! residual risk is a `debugfs` parser bug on hostile input; for defence in depth
//! the caller may run this as the dropped build uid or inside a throwaway VM.
//!
//! IMPORTANT: `debugfs` exits 0 even when the requested file does not exist (it
//! prints `File not found by ext2_lookup` and creates no output). Success is
//! therefore determined by whether the destination file was actually written —
//! never by the process exit status.

use anyhow::{Context, Result, bail};
use std::path::Path;
use crate::host_io::IoClass;

/// Dump one known file from the untrusted ext4 `image` to `dest` on the host via
/// `debugfs` (no mount). `guest_path` is absolute within the image (e.g.
/// `/status`). Returns `Ok(true)` if the file existed and was written, `Ok(false)`
/// if it was genuinely absent in a READABLE image, and `Err` if `debugfs` could not
/// open/parse the image at all (bad superblock, short read, corrupt/hostile fs).
///
/// Distinguishing "file absent" from "image unreadable" is load-bearing for callers
/// that must fail safe (the baselayers GC reaps shared blobs a project no longer
/// references; mistaking an unreadable metadata image for "references nothing" would
/// wrongly delete a live cross-tenant blob). `debugfs` exits 0 in both cases, so the
/// signal is its stderr: a genuine miss prints `File not found by ext2_lookup`.
///
/// `guest_path` and `dest` must be whitespace-free: `debugfs -R` splits its
/// request string on whitespace. Callers control both (fixed output-contract
/// names; host paths under the data dir), so this is an invariant, not a guess.
///
/// `max_bytes` caps what the dump may write to the host: a file whose inode claims more is
/// an error, refused before anything is written (the guest sizes its files, and an ext4
/// inode can claim terabytes of holes). The dump writes at most the inode's size, so the
/// host write is bounded by whatever the caller reserved for it.
///
/// `class` says whose I/O the dump is (every reader here takes one): a build collecting its
/// output passes its [`IoClass::Build`]; a tenant-facing read (a wake reading a project's metadata image, the
/// baselayers GC) passes [`IoClass::Service`], so it never waits behind a build's budget.
pub fn dump_file(
    image: &Path,
    guest_path: &str,
    dest: &Path,
    max_bytes: u64,
    class: IoClass<'_>,
) -> Result<bool> {
    let dest_str = dest
        .to_str()
        .with_context(|| format!("non-UTF-8 dest path {}", dest.display()))?;
    if guest_path.contains(char::is_whitespace) || dest_str.contains(char::is_whitespace) {
        bail!("debugfs dump paths must be whitespace-free: {guest_path:?} -> {dest_str:?}");
    }
    match inode_size(image, guest_path, class)? {
        None => return Ok(false),
        Some(n) if n > max_bytes => bail!(
            "{guest_path} in the build output is {n} bytes, over the {max_bytes}-byte limit \
             for collecting it"
        ),
        Some(_) => {}
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Dump to a sibling temp path and rename into place: `debugfs` creates its destination
    // with O_CREAT|O_TRUNC, so dumping straight onto `dest` would write THROUGH an existing
    // hard link (a build-cache entry, or a live deployment's app layer sharing that inode).
    let tmp = dest.with_file_name(format!(
        ".dump-{}-{}.tmp",
        std::process::id(),
        dest.file_name().and_then(|s| s.to_str()).unwrap_or("out")
    ));
    let tmp_str = tmp
        .to_str()
        .with_context(|| format!("non-UTF-8 temp path {}", tmp.display()))?;
    if tmp_str.contains(char::is_whitespace) {
        bail!("debugfs dump paths must be whitespace-free: {tmp_str:?}");
    }
    let _ = std::fs::remove_file(&tmp);

    let out = crate::host_io::command_as(class, "debugfs")?
        .arg("-R")
        .arg(format!("dump {guest_path} {tmp_str}"))
        .arg(image)
        .output()
        .with_context(|| {
            format!(
                "run debugfs dump {guest_path} from {} (is e2fsprogs installed?)",
                image.display()
            )
        })?;
    // Exit status is unreliable (0 even on a missing file AND on a failed open), so
    // the destination file is the success signal. When nothing was written, the stderr
    // tells us WHY: a genuine miss in a readable image says `File not found by
    // ext2_lookup`; anything else (bad superblock, short read, …) means debugfs could
    // not open/parse the image — surface that as an error so fail-safe callers don't
    // treat a corrupt image as "file absent".
    if tmp.exists() {
        let _ = std::fs::remove_file(dest);
        std::fs::rename(&tmp, dest)
            .with_context(|| format!("move dumped {guest_path} into {}", dest.display()))?;
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("File not found") {
        Ok(false)
    } else {
        bail!(
            "debugfs could not read {guest_path} from {} (unreadable/corrupt image?): {}",
            image.display(),
            stderr.trim()
        )
    }
}

/// Read a known file out of the untrusted `image`, capped at `max_bytes` (keeping
/// the *tail* when larger, since logs are most useful at the end). Returns `None`
/// if the file is absent. The file is streamed through `debugfs cat` and only its tail is
/// kept: the guest sizes the file (up to the whole output drive, or terabytes of holes), so
/// it is never read into host memory whole, and nothing is written to the host disk. For a
/// file that should only ever be tiny, use [`read_small`], which never streams an oversized
/// one at all.
///
/// A file whose inode claims more than the image's own length is mostly holes no real log
/// has; streaming it would only burn host time, so it is an error.
pub fn read_capped(
    image: &Path,
    guest_path: &str,
    max_bytes: usize,
    class: IoClass<'_>,
) -> Result<Option<Vec<u8>>> {
    let Some(size) = inode_size(image, guest_path, class)? else {
        return Ok(None);
    };
    let image_len = std::fs::metadata(image)
        .with_context(|| format!("stat {}", image.display()))?
        .len();
    if size > image_len {
        bail!(
            "{guest_path} claims {size} bytes, more than its {image_len}-byte image holds; \
             not reading it"
        );
    }
    cat_tail(image, guest_path, max_bytes, class).map(Some)
}

/// Read a known file out of the untrusted `image` WHOLE, into memory, refusing (an error,
/// nothing read) one whose inode claims more than `max_bytes`. Returns `None` if the file is
/// absent. For small structured files (JSON indexes and manifests) the host must parse in
/// full: nothing touches the host disk.
pub fn read_whole(
    image: &Path,
    guest_path: &str,
    max_bytes: usize,
    class: IoClass<'_>,
) -> Result<Option<Vec<u8>>> {
    match inode_size(image, guest_path, class)? {
        None => Ok(None),
        Some(n) if n > max_bytes as u64 => {
            bail!("{guest_path} in the build output is {n} bytes, over the {max_bytes}-byte limit")
        }
        Some(_) => cat_tail(image, guest_path, max_bytes, class).map(Some),
    }
}

/// Stream `guest_path` out of `image` with `debugfs -R "cat …"` (no mount, no host file) and
/// keep its last `max_bytes`. The caller has already checked the file exists.
fn cat_tail(
    image: &Path,
    guest_path: &str,
    max_bytes: usize,
    class: IoClass<'_>,
) -> Result<Vec<u8>> {
    use std::io::Read;
    if guest_path.contains(char::is_whitespace) {
        bail!("debugfs cat path must be whitespace-free: {guest_path:?}");
    }
    let mut child = crate::host_io::command_as(class, "debugfs")?
        .arg("-R")
        .arg(format!("cat {guest_path}"))
        .arg(image)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("run debugfs cat {guest_path} on {}", image.display()))?;
    let mut stdout = child.stdout.take().context("debugfs stdout")?;
    let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let read = loop {
        match stdout.read(&mut chunk) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                tail.extend(&chunk[..n]);
                let over = tail.len().saturating_sub(max_bytes);
                tail.drain(..over);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    drop(stdout);
    let status = child.wait().context("wait for debugfs cat")?;
    read.with_context(|| format!("read {guest_path} from {}", image.display()))?;
    if !status.success() {
        bail!(
            "debugfs cat {guest_path} on {} failed ({status})",
            image.display()
        );
    }
    Ok(tail.into())
}

/// The size the image's inode for `guest_path` claims, via `debugfs -R "stat …"` (no mount,
/// nothing dumped). `None` if the file is absent. `guest_path` must be whitespace-free.
pub fn inode_size(image: &Path, guest_path: &str, class: IoClass<'_>) -> Result<Option<u64>> {
    if guest_path.contains(char::is_whitespace) {
        bail!("debugfs stat path must be whitespace-free: {guest_path:?}");
    }
    let out = crate::host_io::command_as(class, "debugfs")?
        .arg("-R")
        .arg(format!("stat {guest_path}"))
        .arg(image)
        .output()
        .with_context(|| format!("run debugfs stat {guest_path} on {}", image.display()))?;
    if String::from_utf8_lossy(&out.stderr).contains("File not found") {
        return Ok(None);
    }
    // `stat` prints e.g. `User:     0   Group:     0   Project: 0   Size: 2`.
    let stdout = String::from_utf8_lossy(&out.stdout);
    let size = stdout
        .split_whitespace()
        .skip_while(|t| *t != "Size:")
        .nth(1)
        .and_then(|v| v.parse().ok());
    match size {
        Some(n) => Ok(Some(n)),
        None => bail!(
            "debugfs could not stat {guest_path} in {} (unreadable/corrupt image?)",
            image.display()
        ),
    }
}

/// Read a file that the output contract says is tiny (`/status`, `/oom_kills`). One whose
/// inode claims more than `max_bytes` is treated as absent WITHOUT being dumped, so a
/// hostile guest can't make the host stream a drive-sized file to read 32 bytes of it; the
/// guest only loses its own status. Never mounts (`stat` + `cat`, both debugfs).
pub fn read_small(
    image: &Path,
    guest_path: &str,
    max_bytes: usize,
    class: IoClass<'_>,
) -> Result<Option<Vec<u8>>> {
    match inode_size(image, guest_path, class)? {
        Some(n) if n <= max_bytes as u64 => cat_tail(image, guest_path, max_bytes, class).map(Some),
        _ => Ok(None),
    }
}

/// Read and parse the build-runner's `/status` file (the build's exit code).
/// `None` if absent (e.g. the guest crashed before writing it) or unparseable.
pub fn read_status(image: &Path, class: IoClass<'_>) -> Result<Option<i32>> {
    let Some(bytes) = read_small(image, "/status", 32, class)? else {
        return Ok(None);
    };
    Ok(String::from_utf8_lossy(&bytes).trim().parse::<i32>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-trips a real ext4 image — only runs where `mkfs.ext4` + `debugfs`
    /// exist (skips cleanly in a bare CI sandbox). Exercises the missing-file,
    /// binary-safety, and tail-cap behaviours the orchestrator relies on.
    #[test]
    fn reads_known_files_without_mounting() {
        let b = IoClass::unplaced_build();
        fn have(bin: &str) -> bool {
            std::process::Command::new(bin)
                .arg("-V")
                .output()
                .map(|o| o.status.success() || !o.stderr.is_empty() || !o.stdout.is_empty())
                .unwrap_or(false)
        }
        if !have("debugfs")
            || std::process::Command::new("mkfs.ext4")
                .arg("-V")
                .output()
                .is_err()
        {
            eprintln!("skipping: debugfs/mkfs.ext4 unavailable");
            return;
        }

        let dir = std::env::temp_dir().join(format!("jkb-bo-test-{}", std::process::id()));
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("status"), b"0\n").unwrap();
        let wasm: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("artifact.wasm"), &wasm).unwrap();
        std::fs::write(src.join("build.log"), vec![b'x'; 100_000]).unwrap();

        let img = dir.join("out.img");
        assert!(
            std::process::Command::new("truncate")
                .args(["-s", "16M"])
                .arg(&img)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("mkfs.ext4")
                .args(["-F", "-q", "-O", "^has_journal", "-d"])
                .arg(&src)
                .arg(&img)
                .status()
                .unwrap()
                .success()
        );

        // status parses
        assert_eq!(read_status(&img, b).unwrap(), Some(0));
        // binary artifact round-trips byte-for-byte
        let got = dir.join("got.wasm");
        assert!(dump_file(&img, "/artifact.wasm", &got, 4096, b).unwrap());
        assert_eq!(std::fs::read(&got).unwrap(), wasm);
        // a file over the caller's cap is refused BEFORE anything is written to the host
        let capped = dir.join("capped.wasm");
        let e = dump_file(&img, "/artifact.wasm", &capped, 4095, b).unwrap_err();
        assert!(
            format!("{e:#}").contains("over the 4095-byte limit"),
            "{e:#}"
        );
        assert!(!capped.exists());
        assert!(
            std::fs::read_dir(&dir).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".dump-")),
            "no partial dump left behind"
        );
        // absent file → false, no dest created
        let absent = dir.join("nope");
        assert!(!dump_file(&img, "/does-not-exist", &absent, u64::MAX, b).unwrap());
        assert!(!absent.exists());
        // whole reads: in memory, refused over the cap, None when absent
        assert_eq!(
            read_whole(&img, "/artifact.wasm", 4096, b).unwrap(),
            Some(wasm.clone())
        );
        assert!(read_whole(&img, "/artifact.wasm", 4095, b).is_err());
        assert_eq!(read_whole(&img, "/does-not-exist", 4096, b).unwrap(), None);
        // oversized log is tail-capped
        let log = read_capped(&img, "/build.log", 16 * 1024, b)
            .unwrap()
            .unwrap();
        assert_eq!(log.len(), 16 * 1024);
        // ...and streamed, never dumped beside the image
        assert!(
            std::fs::read_dir(&dir).unwrap().all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".dbgread-")),
            "read_capped must not write a host temp file"
        );
        // a should-be-tiny file that isn't is refused without being dumped; absent is None
        assert_eq!(
            read_small(&img, "/status", 32, b).unwrap(),
            Some(b"0\n".to_vec())
        );
        assert_eq!(read_small(&img, "/build.log", 32, b).unwrap(), None);
        assert_eq!(read_small(&img, "/does-not-exist", 32, b).unwrap(), None);
        assert_eq!(inode_size(&img, "/build.log", b).unwrap(), Some(100_000));

        // A CORRUPT/unreadable image must ERROR, not read as "file absent" — the
        // load-bearing distinction the baselayers GC relies on to fail safe.
        let corrupt = dir.join("corrupt.img");
        std::fs::write(&corrupt, vec![0u8; 4096]).unwrap();
        assert!(
            dump_file(&corrupt, "/status", &dir.join("x"), u64::MAX, b).is_err(),
            "an unreadable image must Err, not Ok(false)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Seal-time build-cache capture ([`BuildVmConfig::persist_cache_from_seal`]): pause the
//! VM at the seal, copy its cache image as raw bytes, and decide at teardown which image
//! (if any) persists. Gated on the guest's [`CACHE_SYNCED_MARKER`].

use super::{BuildVm, BuildVmConfig, SealFn};
use crate::firecracker::FirecrackerClient;
use crate::jailer::JailerLayout;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::process::Command;
use tracing::warn;

impl BuildVm {
    /// Seal, capturing the cache (see [`BuildVmConfig::persist_cache_from_seal`]):
    /// pause → seal → copy the cache image → resume. The pause makes the copy exact:
    /// no guest write lands mid-copy, and the guest can't observe the seal (so can't
    /// start COMPILE) until it resumes. Sealing before copying keeps the network drop
    /// independent of a multi-GiB copy. The guest's own seal wait fails closed, so it
    /// can't have started COMPILE before the pause either. A failed seal fails the build
    /// (the VM is killed); a skipped or failed capture only means nothing persists.
    pub(super) async fn seal_capturing_cache(
        id: &str,
        config: &BuildVmConfig,
        layout: &JailerLayout,
        client: &FirecrackerClient,
        seal: &SealFn,
        synced: &AtomicBool,
        capture: &std::sync::Mutex<SealCapture>,
    ) -> Result<()> {
        set_capture(capture, SealCapture::Started);
        // `None` = the pause call timed out: it may still land after any resume we send,
        // stranding the VM paused, so that run is failed (killed) once sealed.
        let paused = match tokio::time::timeout(SEAL_PAUSE_TIMEOUT, client.pause_vm()).await {
            Ok(Ok(())) => Some(true),
            Ok(Err(e)) => {
                warn!(id, error = %e, "could not pause build VM at the seal; its cache will not persist");
                Some(false)
            }
            Err(_) => None,
        };
        let sealed = seal().await;
        if paused == Some(true)
            && sealed.is_ok()
            && let Some(cache) = &config.cache_drive
        {
            if !synced.load(Ordering::SeqCst) {
                // An old toolchain, or a fetch force-sealed at the deadline: the image
                // may hold unflushed (torn) state, so persisting it could break every
                // later build of this project. Start cold instead.
                warn!(
                    id,
                    "guest never reported a synced cache before the seal; it will not persist"
                );
            } else {
                let (from, to) = (layout.drives_dir.join("cache.img"), capture_path(cache));
                let copy = copy_image_sparse(&from, &to);
                match tokio::time::timeout(CACHE_CAPTURE_TIMEOUT, copy).await {
                    Ok(Ok(())) => set_capture(capture, SealCapture::Captured(to)),
                    Ok(Err(e)) => {
                        warn!(id, error = %e, "could not capture the build cache at the seal; it will not persist");
                        let _ = std::fs::remove_file(&to);
                    }
                    Err(_) => {
                        // The timed-out `cp` was killed on drop.
                        warn!(
                            id,
                            timeout_secs = CACHE_CAPTURE_TIMEOUT.as_secs(),
                            "capturing the build cache at the seal timed out; it will not persist"
                        );
                        let _ = std::fs::remove_file(&to);
                    }
                }
            }
        }
        // A failed seal leaves the network up: fail (the caller kills the VM) WITHOUT
        // resuming, so the guest never runs again.
        sealed.context("seal the build network")?;
        match paused {
            Some(true) => client
                .resume_vm()
                .await
                .context("resume build VM after sealing"),
            Some(false) => Ok(()),
            None => bail!(
                "pausing the build VM at the seal timed out after {}s",
                SEAL_PAUSE_TIMEOUT.as_secs()
            ),
        }
    }
}

/// Max wait for Firecracker to pause a build VM at the seal. Past it the seal goes
/// ahead without a capture.
const SEAL_PAUSE_TIMEOUT: Duration = Duration::from_secs(10);

/// Max time the VM stays paused while its cache image is copied. The image is sparse
/// and capped (4 GiB on prod), so a healthy disk copies it in seconds; past this the
/// capture is abandoned (nothing persists) rather than billing a stalled copy.
const CACHE_CAPTURE_TIMEOUT: Duration = Duration::from_secs(120);

/// Progress of the seal-time cache capture ([`BuildVmConfig::persist_cache_from_seal`]),
/// written by the seal and read at teardown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SealCapture {
    /// The seal never began.
    NotReached,
    /// The seal began but no usable copy exists (pause/seal/copy failed or timed out,
    /// the guest never reported a synced cache, or the run died mid-capture).
    Started,
    /// The cache image as of the seal was copied to this path, beside the cache.
    Captured(PathBuf),
}

/// What teardown does with the cache image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CacheDisposition {
    /// Move the live (in-jail) image back.
    KeepLive,
    /// Promote this copy taken at the seal; the live image goes with the jail.
    KeepSealed(PathBuf),
    /// Persist nothing; the next build starts from an empty cache.
    Drop,
}

/// The persistence rule, as a pure function so the table is testable. With
/// `persist_from_seal`, ONLY a completed seal-time capture persists — never the live
/// image, whose post-seal writes are exactly what must not survive.
pub(super) fn cache_disposition(persist_from_seal: bool, capture: &SealCapture) -> CacheDisposition {
    match (persist_from_seal, capture) {
        (false, _) => CacheDisposition::KeepLive,
        (true, SealCapture::Captured(copy)) => CacheDisposition::KeepSealed(copy.clone()),
        (true, SealCapture::NotReached | SealCapture::Started) => CacheDisposition::Drop,
    }
}

pub(super) fn set_capture(capture: &std::sync::Mutex<SealCapture>, to: SealCapture) {
    if let Ok(mut c) = capture.lock() {
        *c = to;
    }
}

/// A fresh path for this run's seal-time copy of `cache`: beside it (same fs as the
/// jail, outside it, so the jailed VMM can't reach it) and unique per run, so a
/// cancelled earlier run's `cp` can never write into this run's capture.
fn capture_path(cache: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let mut name = capture_prefix(cache);
    name.push(format!("{}-{nanos}", std::process::id()));
    cache.with_file_name(name)
}

/// `<cache file name>.sealed-` — every capture of `cache` starts with this.
fn capture_prefix(cache: &Path) -> std::ffi::OsString {
    let mut name = cache.file_name().unwrap_or_default().to_os_string();
    name.push(".sealed-");
    name
}

/// fsync a (regular, host-written) file off the async workers. `false` on any error.
pub(super) async fn fsync_file(path: &Path) -> bool {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::File::open(path).and_then(|f| f.sync_all()))
        .await
        .is_ok_and(|r| r.is_ok())
}

/// Remove every capture file of `cache` (regular files only; never recurses).
pub(super) fn remove_stale_captures(cache: &Path) {
    let (Some(dir), prefix) = (cache.parent(), capture_prefix(cache)) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name()
            .as_encoded_bytes()
            .starts_with(prefix.as_encoded_bytes())
            && e.file_type().is_ok_and(|t| t.is_file())
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Copy a guest-written image as raw bytes, keeping it sparse. `cp` never interprets
/// the contents, so this stays inside threat-model P0-3 (the host never parses a
/// guest filesystem). The source must be a regular file (not a planted symlink), and
/// `-T` stops `cp` copying INTO a directory at the destination. Killed if the caller
/// is dropped (e.g. the capture timed out).
async fn copy_image_sparse(from: &Path, to: &Path) -> Result<()> {
    let meta =
        std::fs::symlink_metadata(from).with_context(|| format!("stat {}", from.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", from.display());
    }
    let status = Command::new("cp")
        .arg("--sparse=always")
        .arg("-T")
        .arg("--")
        .arg(from)
        .arg(to)
        .kill_on_drop(true)
        .status()
        .await
        .context("spawn cp")?;
    if !status.success() {
        bail!("cp {} -> {}: {status}", from.display(), to.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn cache_disposition_persists_only_a_completed_capture() {
        use CacheDisposition::*;
        let copy = PathBuf::from("/c/rust.img.sealed-1-2");
        let all = [
            SealCapture::NotReached,
            SealCapture::Started,
            SealCapture::Captured(copy.clone()),
        ];
        // Legacy mode: the live image always goes back.
        for c in &all {
            assert_eq!(cache_disposition(false, c), KeepLive);
        }
        // Seal mode: the completed capture, or nothing — never the live image.
        assert_eq!(
            cache_disposition(true, &SealCapture::Captured(copy.clone())),
            KeepSealed(copy)
        );
        assert_eq!(cache_disposition(true, &SealCapture::Started), Drop);
        assert_eq!(cache_disposition(true, &SealCapture::NotReached), Drop);
    }

    #[test]
    fn captures_are_unique_siblings_and_swept() {
        let dir = std::env::temp_dir().join(format!("jkb-cache-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("rust.img");
        let (a, b) = (capture_path(&cache), capture_path(&cache));
        assert_ne!(a, b, "each run gets its own capture path");
        assert_eq!(a.parent(), Some(dir.as_path()));
        assert!(
            a.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("rust.img.sealed-")
        );

        std::fs::write(&cache, b"live").unwrap();
        std::fs::write(&a, b"stale").unwrap();
        std::fs::write(dir.join("trunk.img.sealed-9-9"), b"other cache").unwrap();
        std::fs::create_dir_all(dir.join("rust.img.sealed-dir")).unwrap();
        remove_stale_captures(&cache);
        assert!(!a.exists(), "stale capture swept");
        assert!(cache.exists(), "the cache itself untouched");
        assert!(
            dir.join("trunk.img.sealed-9-9").exists(),
            "another cache's capture untouched"
        );
        assert!(
            dir.join("rust.img.sealed-dir").is_dir(),
            "never removes directories"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn copy_image_sparse_keeps_bytes_and_holes() {
        use std::io::{Seek, SeekFrom};
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("jkb-cache-copy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("cache.img"), dir.join("cache.img.sealed-1"));

        // 64 MiB sparse image with data at the start and deep inside.
        let mut f = std::fs::File::create(&from).unwrap();
        f.set_len(64 << 20).unwrap();
        f.write_all(b"head").unwrap();
        f.seek(SeekFrom::Start(40 << 20)).unwrap();
        f.write_all(b"deep").unwrap();
        drop(f);
        std::fs::write(&to, b"stale capture").unwrap(); // overwritten, not appended

        copy_image_sparse(&from, &to).await.unwrap();
        let (a, b) = (std::fs::read(&from).unwrap(), std::fs::read(&to).unwrap());
        assert_eq!(a, b, "byte-identical copy");
        let allocated = std::fs::metadata(&to).unwrap().blocks() * 512;
        assert!(
            allocated < 1 << 20,
            "copy stayed sparse ({allocated} bytes allocated)"
        );

        assert!(
            copy_image_sparse(&dir.join("missing.img"), &to)
                .await
                .is_err()
        );
        // Never through a symlink, never into a directory.
        let link = dir.join("link.img");
        std::os::unix::fs::symlink(&from, &link).unwrap();
        assert!(
            copy_image_sparse(&link, &dir.join("via-link"))
                .await
                .is_err()
        );
        std::fs::create_dir_all(dir.join("adir")).unwrap();
        assert!(copy_image_sparse(&from, &dir.join("adir")).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

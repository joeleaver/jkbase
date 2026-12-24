//! Seal-time build-cache capture ([`BuildVmConfig::persist_cache_from_seal`]): pause the
//! VM at the seal, copy its cache image as raw bytes, and decide at teardown which image
//! (if any) is handed back to the caller to persist. Gated on the guest's
//! [`CACHE_SYNCED_MARKER`].

use super::{BuildVm, BuildVmConfig, CaptureRoom, ReturnedCache, SealFn};
use crate::firecracker::FirecrackerClient;
use crate::jailer::JailerLayout;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::{info, warn};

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
        record: &super::SealRecord,
    ) -> Result<()> {
        let capture = &record.capture;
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
            } else if let Some(why) = capture_room_refusal(
                config.cache_capture_room.as_ref(),
                &layout.drives_dir.join("cache.img"),
            )
            .await
            {
                warn!(id, reason = %why, "skipping the build cache capture at the seal; it will not persist");
            } else {
                let (from, to) = (layout.drives_dir.join("cache.img"), capture_path(cache));
                let copy = copy_image_sparse(&from, &to, &config.host_io);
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
        // Only now, with the network verifiably gone, may the guest see the compile cache — and
        // before the resume, so it is there when the guest looks. Not on a timed-out pause: that
        // run is failed below.
        if sealed.is_ok() && paused.is_some() {
            Self::attach_compile_cache(id, config, layout, client, &record.compile_cache).await;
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

impl BuildVm {
    /// Teardown's cache step: apply [`cache_disposition`] and hand the image to keep back
    /// as a [`ReturnedCache`] beside `cache` — moved OUT of the jail first (the live image)
    /// or already there (the capture). Only a regular file that fsyncs is returned: never
    /// a planted symlink, and never an image a host crash could leave torn. Everything
    /// else of this cache's (this run's unkept copy, a cancelled run's leftovers) is swept.
    pub(super) async fn return_cache(
        config: &BuildVmConfig,
        layout: &JailerLayout,
        cache: &Path,
        capture: &SealCapture,
    ) -> Option<ReturnedCache> {
        let keep = match cache_disposition(config.persist_cache_from_seal, capture) {
            CacheDisposition::KeepLive => {
                let out = unique_sibling(cache, RETURNED_INFIX);
                // The VMM is dead; the rename takes the in-jail entry as-is (a symlink stays
                // a symlink), so the regular-file check runs on the moved entry, outside the
                // jail, where nothing jailed can swap it.
                match std::fs::rename(layout.drives_dir.join("cache.img"), &out) {
                    Ok(()) => Some((out, false)),
                    Err(e) => {
                        warn!(error = %e, cache = %cache.display(),
                              "could not move the build cache image out of the jail; it will not persist");
                        None
                    }
                }
            }
            CacheDisposition::KeepSealed(copy) => Some((copy, true)),
            CacheDisposition::Drop => {
                info!(cache = %cache.display(), ?capture,
                      "build cache not persisted (nothing captured at the seal); next build starts cold");
                None
            }
        };
        let returned = match keep {
            Some((path, sealed)) => {
                // `cp` doesn't fsync, and an image torn by a host crash would be re-captured
                // on every build.
                let regular = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
                if regular && fsync_file(&path).await {
                    Some(ReturnedCache { path, sealed })
                } else {
                    warn!(cache = %cache.display(), from = %path.display(),
                          "build cache image is not a durable regular file; it will not persist");
                    let _ = std::fs::remove_file(&path);
                    None
                }
            }
            None => None,
        };
        sweep_leftovers_except(cache, returned.as_ref().map(|r| r.path.as_path()));
        returned
    }
}

/// Max wait for Firecracker to pause a build VM at the seal. Past it the seal goes
/// ahead without a capture.
const SEAL_PAUSE_TIMEOUT: Duration = Duration::from_secs(10);

/// Max time the VM stays paused while its cache image is copied; past this the capture is
/// abandoned (nothing persists, the next build starts cold) rather than billing a stalled
/// copy. Not sized for an idle disk: the copy runs under the host-wide build I/O cap, where a
/// 1.5 GiB cache of 128 KiB requests takes ~100 s alone and twice that beside another
/// target's. It counts against the VM's own timeout, so a longer copy leaves less time to
/// compile rather than a longer-lived VM, and it must end before the guest gives up on the
/// seal ([`SEAL_MARGIN`]).
const CACHE_CAPTURE_TIMEOUT: Duration = Duration::from_secs(240);

/// What the guest's wait for the seal must cover besides the pause and the copy: checking there
/// is room for the copy, deleting a partial one, tearing the network down, attaching the compile
/// cache (up to 10 s), resuming, and the guest's own probes (up to ~12 s). The firewall commands
/// and the resume have no bound of their own; they normally take well under a second.
const SEAL_MARGIN: Duration = Duration::from_secs(30);

// The guest's clock may count the pause, so a copy past its wait would fail the build it was
// only meant to speed up.
const _: () = assert!(
    SEAL_PAUSE_TIMEOUT.as_secs() + CACHE_CAPTURE_TIMEOUT.as_secs() + SEAL_MARGIN.as_secs()
        <= jkbuild_types::SEAL_WAIT_MAX_SECS
);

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
    /// Return the live (in-jail) image.
    KeepLive,
    /// Return this copy taken at the seal; the live image goes with the jail.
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

/// Why the capture of the live image at `image` must be skipped under `room`, if it must. The
/// copy writes at most the image's allocated blocks (`cp --sparse=always` keeps holes), which
/// a guest controls up to the image's logical size.
/// Both reads touch the filesystem, so they run on the blocking pool, never on a runtime
/// thread.
async fn capture_room_refusal(room: Option<&CaptureRoom>, image: &Path) -> Option<String> {
    let room = room?;
    let (allowance, headroom, image) = (room.allowance_bytes, room.headroom.clone(), image.to_path_buf());
    let decided = tokio::task::spawn_blocking(move || {
        let allocated = std::fs::symlink_metadata(&image)
            .map(|m| std::os::unix::fs::MetadataExt::blocks(&m).saturating_mul(512))
            .map_err(anyhow::Error::from);
        capture_skip_reason(allocated, allowance, headroom())
    })
    .await;
    match decided {
        Ok(why) => why,
        Err(e) => Some(format!("could not check the capture's room: {e}")),
    }
}

/// The capture-room rule, as a pure function so it is testable: copy only when the image's
/// allocated size is known and fits both the VM's reserved allowance and the host's headroom
/// (free minus reserve). Anything unknown skips (fail closed).
pub(super) fn capture_skip_reason(
    allocated: Result<u64>,
    allowance: u64,
    headroom: Result<u64>,
) -> Option<String> {
    let allocated = match allocated {
        Ok(a) => a,
        Err(e) => return Some(format!("could not read the live image's size: {e:#}")),
    };
    if allocated > allowance {
        return Some(format!(
            "the live image holds {allocated} bytes, more than its {allowance}-byte capture allowance"
        ));
    }
    match headroom {
        Ok(h) if allocated > h => Some(format!(
            "the live image holds {allocated} bytes, more than the {h} bytes the host can spare"
        )),
        Ok(_) => None,
        Err(e) => Some(format!("could not read the host's free disk space: {e:#}")),
    }
}

pub(super) fn set_capture(capture: &std::sync::Mutex<SealCapture>, to: SealCapture) {
    if let Ok(mut c) = capture.lock() {
        *c = to;
    }
}

/// Infix of a seal-time copy of a cache image.
const SEALED_INFIX: &str = ".sealed-";
/// Infix of a live cache image moved out of a finished run's jail.
pub(super) const RETURNED_INFIX: &str = ".returned-";

/// A fresh path for this run's seal-time copy of `cache`: beside it (same fs as the
/// jail, outside it, so the jailed VMM can't reach it) and unique per run, so a
/// cancelled earlier run's `cp` can never write into this run's capture.
fn capture_path(cache: &Path) -> PathBuf {
    unique_sibling(cache, SEALED_INFIX)
}

/// `<cache file name><infix><pid>-<nanos>`, beside `cache`.
pub(super) fn unique_sibling(cache: &Path, infix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let mut name = prefixed(cache, infix);
    name.push(format!("{}-{nanos}", std::process::id()));
    cache.with_file_name(name)
}

/// `<cache file name><infix>` — every sibling of that kind starts with this.
fn prefixed(cache: &Path, infix: &str) -> std::ffi::OsString {
    let mut name = cache.file_name().unwrap_or_default().to_os_string();
    name.push(infix);
    name
}

/// fsync a (regular, host-written) file off the async workers. `false` on any error.
pub(super) async fn fsync_file(path: &Path) -> bool {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::File::open(path).and_then(|f| f.sync_all()))
        .await
        .is_ok_and(|r| r.is_ok())
}

/// Remove every capture or returned image of `cache` a run left beside it (regular files
/// only; never recurses). The caller of [`BuildVm::run_returning_cache`] runs this once it
/// has promoted or discarded the image it got back — and before a build attaches the
/// cache, under the same per-cache lock, so a cancelled run's leftovers never pile up.
pub fn sweep_cache_leftovers(cache: &Path) {
    sweep_leftovers_except(cache, None);
}

pub(super) fn sweep_leftovers_except(cache: &Path, keep: Option<&Path>) {
    let Some(dir) = cache.parent() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let prefixes = [prefixed(cache, SEALED_INFIX), prefixed(cache, RETURNED_INFIX)];
    for e in entries.flatten() {
        let name = e.file_name();
        if prefixes
            .iter()
            .any(|p| name.as_encoded_bytes().starts_with(p.as_encoded_bytes()))
            && e.file_type().is_ok_and(|t| t.is_file())
            && keep != Some(e.path().as_path())
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Copy a guest-written image as raw bytes, keeping it sparse. `cp` never interprets
/// the contents, so this stays inside threat-model P0-3 (the host never parses a
/// guest filesystem). The source must be a regular file (not a planted symlink), and
/// `-T` stops `cp` copying INTO a directory at the destination. Killed if the caller
/// is dropped (e.g. the capture timed out). Build I/O, in `io`'s group: up to the whole cache
/// drive, so never in a group another build's helpers wait in.
async fn copy_image_sparse(from: &Path, to: &Path, io: &crate::host_io::BuildIo) -> Result<()> {
    let meta =
        std::fs::symlink_metadata(from).with_context(|| format!("stat {}", from.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", from.display());
    }
    let status = io
        .tokio_command("cp")?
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
    fn capture_copies_only_what_fits_the_allowance_and_the_host() {
        let err = || Err(anyhow::anyhow!("statvfs failed"));
        // Fits both bounds (equality fits).
        assert_eq!(capture_skip_reason(Ok(4), 4, Ok(4)), None);
        assert_eq!(capture_skip_reason(Ok(0), 0, Ok(0)), None);
        // Over the VM's own allowance, however much the host has.
        let why = capture_skip_reason(Ok(5), 4, Ok(u64::MAX)).unwrap();
        assert!(why.contains("capture allowance"), "{why}");
        // Over what the host can spare beyond its reserve.
        let why = capture_skip_reason(Ok(3), 4, Ok(2)).unwrap();
        assert!(why.contains("host can spare"), "{why}");
        // Anything unknown skips: never copy blind.
        assert!(
            capture_skip_reason(Ok(1), 4, err())
                .unwrap()
                .contains("free disk")
        );
        assert!(
            capture_skip_reason(err(), 4, Ok(4))
                .unwrap()
                .contains("size")
        );
    }

    #[tokio::test]
    async fn capture_room_reads_the_live_images_allocated_blocks() {
        let dir = std::env::temp_dir().join(format!("jkb-cache-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let image = dir.join("cache.img");
        // 1 GiB logical, nearly nothing allocated: a sparse image's holes cost nothing.
        std::fs::File::create(&image)
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        let room = |allowance, headroom: u64| CaptureRoom {
            allowance_bytes: allowance,
            headroom: std::sync::Arc::new(move || Ok(headroom)),
        };
        assert_eq!(capture_room_refusal(None, &image).await, None, "unbounded");
        assert_eq!(
            capture_room_refusal(Some(&room(1 << 20, 1 << 20)), &image).await,
            None
        );
        std::fs::write(&image, vec![1u8; 2 << 20]).unwrap();
        assert!(
            capture_room_refusal(Some(&room(1 << 20, u64::MAX)), &image)
                .await
                .is_some()
        );
        assert!(
            capture_room_refusal(Some(&room(4 << 20, 1 << 20)), &image)
                .await
                .is_some()
        );
        assert!(
            capture_room_refusal(Some(&room(4 << 20, 4 << 20)), &dir.join("missing"))
                .await
                .is_some()
        );
        let _ = std::fs::remove_dir_all(&dir);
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
        std::fs::write(&b, b"kept").unwrap();
        let returned = unique_sibling(&cache, RETURNED_INFIX);
        std::fs::write(&returned, b"stale live").unwrap();
        std::fs::write(dir.join("trunk.img.sealed-9-9"), b"other cache").unwrap();
        std::fs::create_dir_all(dir.join("rust.img.sealed-dir")).unwrap();
        sweep_leftovers_except(&cache, Some(&b));
        assert!(b.exists(), "the image being returned is kept");
        sweep_cache_leftovers(&cache);
        assert!(!b.exists(), "then swept like any other");
        assert!(!a.exists(), "stale capture swept");
        assert!(!returned.exists(), "stale returned live image swept");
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
        let io = crate::host_io::BuildIo::unplaced();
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

        copy_image_sparse(&from, &to, &io).await.unwrap();
        let (a, b) = (std::fs::read(&from).unwrap(), std::fs::read(&to).unwrap());
        assert_eq!(a, b, "byte-identical copy");
        let allocated = std::fs::metadata(&to).unwrap().blocks() * 512;
        assert!(
            allocated < 1 << 20,
            "copy stayed sparse ({allocated} bytes allocated)"
        );

        assert!(
            copy_image_sparse(&dir.join("missing.img"), &to, &io)
                .await
                .is_err()
        );
        // Never through a symlink, never into a directory.
        let link = dir.join("link.img");
        std::os::unix::fs::symlink(&from, &link).unwrap();
        assert!(
            copy_image_sparse(&link, &dir.join("via-link"), &io)
                .await
                .is_err()
        );
        std::fs::create_dir_all(dir.join("adir")).unwrap();
        assert!(
            copy_image_sparse(&from, &dir.join("adir"), &io)
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

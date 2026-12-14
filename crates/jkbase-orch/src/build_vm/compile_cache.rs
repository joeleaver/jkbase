//! The compile cache drive ([`BuildVmConfig::compile_cache`], design
//! `rust-compile-cache-design.md` §2.1): attached only AFTER the seal, so nothing that runs
//! while the network is up ever reads what an earlier COMPILE wrote.
//!
//! - At boot `ccache` (`vdf`) is backed by a fresh all-zero [`PLACEHOLDER_BYTES`] file of this
//!   jail's own; the real image stays at its persistent path, outside the jail.
//! - At the seal, once `seal()` returned `Ok`, the image is renamed into the jail and the drive is
//!   repointed at it (`PATCH /drives/ccache`). From the moment the PATCH is sent the image counts
//!   as guest-written ([`CcState::Attempted`]): Firecracker's API has no transaction, so a PATCH
//!   that errored or timed out may still have landed.
//! - At teardown it is returned only if the PATCH was attempted, the guest printed
//!   [`COMPILE_CACHE_SYNCED_MARKER`] AFTER the attach, and the VM powered off by itself; an image
//!   that never reached the PATCH goes back untouched; anything else is deleted.
//!
//! The marker is advisory and that is in-model: a guest that forges it only keeps an unclean
//! image for its own project's later builds, which already run its code as root.

use super::cache::{RETURNED_INFIX, fsync_file, sweep_leftovers_except, unique_sibling};
use super::{BuildOutcome, BuildVm, BuildVmConfig, ReturnedCache};
use crate::firecracker::{Drive, FirecrackerClient};
use crate::jailer::{self, JailerLayout};
use anyhow::{Context, Result};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::{info, warn};

pub use jkbuild_types::{COMPILE_CACHE_CMDLINE_KEY, COMPILE_CACHE_SYNCED_MARKER};

/// The drive id (always attached after `cache`, so the guest sees it as `vdf`).
pub(super) const DRIVE_ID: &str = "ccache";
/// The placeholder's in-jail file name.
const PLACEHOLDER: &str = "ccache-placeholder.img";
/// The real image's in-jail file name, once moved in at the seal.
const IMAGE: &str = "ccache.img";
/// The placeholder's size: 8 sectors, what the guest checks `vdf` against before the seal.
pub(super) const PLACEHOLDER_BYTES: u64 = 4096;
/// Max wait for Firecracker to answer the PATCH. Past it the image still counts as attached.
const PATCH_TIMEOUT: Duration = Duration::from_secs(10);

/// How far this run's compile cache got toward the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CcState {
    /// Still at its persistent path (no seal yet, a failed seal, or a failed move-in).
    NotAttached,
    /// Renamed into the jail, PATCH not yet sent: the guest never saw it.
    InJail,
    /// The PATCH was sent: guest-written from here on.
    Attempted,
}

/// The compile cache's shared run state: written by the seal and the console drains, read at
/// teardown.
#[derive(Debug)]
pub(super) struct CcRun {
    pub(super) state: std::sync::Mutex<CcState>,
    /// Set just before the PATCH: only a marker seen after it counts.
    pub(super) armed: AtomicBool,
    pub(super) synced: AtomicBool,
}

impl Default for CcRun {
    fn default() -> Self {
        Self {
            state: std::sync::Mutex::new(CcState::NotAttached),
            armed: AtomicBool::new(false),
            synced: AtomicBool::new(false),
        }
    }
}

impl CcRun {
    fn set(&self, to: CcState) {
        if let Ok(mut s) = self.state.lock() {
            *s = to;
        }
    }

    /// The state for teardown; a poisoned lock (a panic mid-attach) counts as attempted.
    pub(super) fn get(&self) -> CcState {
        self.state.lock().map(|s| *s).unwrap_or(CcState::Attempted)
    }
}

/// What teardown does with the compile cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CcDisposition {
    /// Never seen by the guest: back to its persistent path, untouched.
    PutBack,
    /// Hand the in-jail image back to the caller to promote.
    Return,
    /// Delete it (it goes with the jail).
    Drop,
}

/// The rule, as a pure function so the table is testable.
pub(super) fn cc_disposition(
    state: CcState,
    synced_after_attach: bool,
    outcome: Option<BuildOutcome>,
) -> CcDisposition {
    match state {
        CcState::NotAttached => CcDisposition::Drop, // nothing in the jail to act on
        CcState::InJail => CcDisposition::PutBack,
        CcState::Attempted if synced_after_attach && outcome == Some(BuildOutcome::Completed) => {
            CcDisposition::Return
        }
        CcState::Attempted => CcDisposition::Drop,
    }
}

impl BuildVm {
    /// Boot half: this jail's own placeholder, owned by the jail uid (a fresh file, never a link).
    pub(super) fn stage_compile_cache_placeholder(
        config: &BuildVmConfig,
        layout: &JailerLayout,
    ) -> Result<()> {
        let path = layout.drives_dir.join(PLACEHOLDER);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("create {}", path.display()))?;
        f.set_len(PLACEHOLDER_BYTES)?;
        drop(f);
        jailer::chown_to(&path, config.uid, config.gid)
    }

    /// Boot half: the `ccache` drive, backed by the placeholder.
    pub(super) async fn set_compile_cache_drive(
        client: &FirecrackerClient,
        layout: &JailerLayout,
    ) -> Result<()> {
        client
            .set_drive(&Drive {
                drive_id: DRIVE_ID.to_string(),
                path_on_host: layout.drive_rel(PLACEHOLDER),
                is_root_device: false,
                is_read_only: false,
            })
            .await
    }

    /// Seal half: move the image in and repoint `ccache` at it. Call only once `seal()` has
    /// returned `Ok`. Never fails the build: whatever goes wrong only means no compile cache.
    pub(super) async fn attach_compile_cache(
        id: &str,
        config: &BuildVmConfig,
        layout: &JailerLayout,
        client: &FirecrackerClient,
        cc: &CcRun,
    ) {
        let Some(image) = &config.compile_cache else {
            return;
        };
        let in_jail = layout.drives_dir.join(IMAGE);
        // A rename never follows a symlink; teardown checks the moved entry is a regular file.
        if let Err(e) = std::fs::rename(image, &in_jail) {
            warn!(id, error = %e, image = %image.display(),
                  "could not move the compile cache into the jail; building without it");
            return;
        }
        cc.set(CcState::InJail);
        if let Err(e) = jailer::chown_to(&in_jail, config.uid, config.gid) {
            warn!(id, error = %e, "could not hand the compile cache to the jail; building without it");
            return;
        }
        cc.armed.store(true, Ordering::SeqCst);
        cc.set(CcState::Attempted);
        let patched =
            tokio::time::timeout(PATCH_TIMEOUT, client.patch_drive(DRIVE_ID, &layout.drive_rel(IMAGE)))
                .await;
        match patched {
            Ok(Ok(())) => info!(id, "compile cache attached after the seal"),
            Ok(Err(e)) => warn!(id, error = %format!("{e:#}"),
                                "attaching the compile cache failed; it will not persist"),
            Err(_) => warn!(id, timeout_secs = PATCH_TIMEOUT.as_secs(),
                            "attaching the compile cache timed out; it will not persist"),
        }
    }

    /// Teardown half: apply [`cc_disposition`]. Runs before the jail is deleted. A returned image
    /// is renamed beside the persistent path and must be a regular file that fsyncs.
    pub(super) async fn return_compile_cache(
        config: &BuildVmConfig,
        layout: &JailerLayout,
        cc: &CcRun,
        outcome: Option<BuildOutcome>,
    ) -> Option<ReturnedCache> {
        let image = config.compile_cache.as_deref()?;
        let in_jail = layout.drives_dir.join(IMAGE);
        let state = cc.get();
        let synced = cc.synced.load(Ordering::SeqCst);
        let returned = match cc_disposition(state, synced, outcome) {
            CcDisposition::PutBack => {
                if let Err(e) = put_back(&in_jail, image) {
                    warn!(error = %e, image = %image.display(),
                          "could not put the unattached compile cache back; next build starts cold");
                }
                None
            }
            CcDisposition::Return => take_out(&in_jail, image).await,
            CcDisposition::Drop => {
                if state == CcState::Attempted {
                    info!(image = %image.display(), synced, ?outcome,
                          "compile cache not kept (the build did not finish it); next build starts cold");
                }
                None
            }
        };
        sweep_leftovers_except(image, returned.as_ref().map(|r| r.path.as_path()));
        returned
    }
}

/// A regular file with no other name: not a symlink or special file, and not hard-linked to
/// another file in the jail (a compromised VMM could link `ccache.img` to one it owns).
fn sole_regular_file(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    m.is_file() && m.nlink() == 1
}

/// Rename the never-attached image back, refusing anything but a sole regular file.
fn put_back(in_jail: &Path, image: &Path) -> std::io::Result<()> {
    if !sole_regular_file(&std::fs::symlink_metadata(in_jail)?) {
        return Err(std::io::Error::other("not a sole regular file"));
    }
    std::fs::rename(in_jail, image)
}

async fn take_out(in_jail: &Path, image: &Path) -> Option<ReturnedCache> {
    let out = unique_sibling(image, RETURNED_INFIX);
    if let Err(e) = std::fs::rename(in_jail, &out) {
        warn!(error = %e, image = %image.display(),
              "could not move the compile cache out of the jail; it will not persist");
        return None;
    }
    let regular = std::fs::symlink_metadata(&out).is_ok_and(|m| sole_regular_file(&m));
    if regular && fsync_file(&out).await {
        Some(ReturnedCache {
            path: out,
            sealed: false,
        })
    } else {
        warn!(image = %image.display(), "compile cache is not a durable regular file; it will not persist");
        let _ = std::fs::remove_file(&out);
        None
    }
}

#[cfg(test)]
#[path = "compile_cache_tests.rs"]
mod tests;

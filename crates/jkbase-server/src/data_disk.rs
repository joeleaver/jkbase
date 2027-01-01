//! Per-project data disks (read-write-once): fenced attach under a disk lease, the RAII
//! [`DiskLeaseGuard`] that releases it, and the quota-capped disk sizing ([`sizing`]).

use crate::ha_lease::DISK_LEASE_TTL;
use crate::platform::PlatformState;
use crate::vm_launch::Launcher;
use crate::vm_lock::VmGuard;
use crate::vm_ops::to_the_end;
use anyhow::{Context, Result};
use jkbase_substrate::disk_copy::Copies;
use jkbase_substrate::{DataDiskProvider, Ensured, FenceToken, Lease, SubstrateError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

mod by_role;
mod sizing;
pub(crate) use by_role::DisksByRole;
pub(crate) use sizing::{DiskBudget, data_disk_mib};

/// How long a boot waits for the disk lease: the attach of one that panicked may still be ending.
const LEASE_WAIT: Duration = Duration::from_secs(5);
const LEASE_POLL: Duration = Duration::from_millis(20);
/// Between attempts to prove a cancelled boot's VM gone.
const REAP_AGAIN: Duration = Duration::from_secs(10);

/// Rename any legacy `{id}.ext4` data disks to LocalLoop's `{id}.img` convention so
/// existing per-project data is picked up by the loop-device-backed provider. File
/// contents are untouched; subsequent boots find no `.ext4` and no-op.
pub(crate) async fn migrate_legacy_data_disks(dir: &Path) -> Result<()> {
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(_) => return Ok(()), // dir absent → nothing to migrate
    };
    while let Some(entry) = rd.next_entry().await? {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("ext4") {
            let img = p.with_extension("img");
            if !tokio::fs::try_exists(&img).await.unwrap_or(false) {
                info!(from = %p.display(), to = %img.display(), "migrating legacy data disk to .img");
                tokio::fs::rename(&p, &img).await?;
            } else {
                // Both exist: the loop-managed `.img` is authoritative (storage accounting
                // and the provider already use it), so the legacy `.ext4` is a dead orphan.
                // Reap it BEST-EFFORT — a stuck orphan (immutable attr / read-only FS) must
                // never abort node startup (this runs under `?` in main, before serving);
                // log and leave it for the next boot rather than bricking the whole host.
                warn!(path = %p.display(), "legacy .ext4 data disk shadowed by an existing .img; reaping the orphan");
                if let Err(e) = tokio::fs::remove_file(&p).await {
                    warn!(path = %p.display(), error = %e, "failed to reap shadowed legacy .ext4 orphan; leaving in place");
                }
            }
        }
    }
    Ok(())
}

/// RAII hold on a fenced data disk for a VM's **boot window**. [`fence_data_disk`]
/// returns it ARMED (lease acquired + disk attached). If it is dropped before
/// [`disarm`](DiskLeaseGuard::disarm) — i.e. the boot was cut short — it asynchronously proves the VM
/// of that boot dead, then detaches the disk + releases the lease, so a failed boot can NEVER leak the
/// lease (a leak would brick the project with `LeaseHeld`/`RwoUnsafe` until the server
/// restarts). On success the caller `disarm`s it and stores the token in `disk_tokens`
/// for teardown-time release.
pub(crate) struct DiskLeaseGuard {
    data_disk: Arc<dyn DataDiskProvider>,
    lease: Arc<dyn Lease>,
    project_id: String,
    token: FenceToken,
    device: PathBuf,
    /// The fence grew an undersized disk (`[volumes].size` or `[database].size` raised). A snapshot of this VM
    /// still believes the old device size, so the caller must cold-boot, not restore.
    pub(crate) grown: bool,
    /// The boot's VM may be using the disk, and a dropped guard can't know whether it is gone: it reaps
    /// it first, and keeps disk and lease until that is proven.
    launcher: Launcher,
    armed: bool,
}

impl DiskLeaseGuard {
    pub(crate) fn device(&self) -> PathBuf {
        self.device.clone()
    }
    /// The loop the records name: the VM's device, or the one under it while a copy is taken.
    pub(crate) fn loop_dev(&self) -> PathBuf {
        let copy = self
            .data_disk
            .copies_of(&self.project_id)
            .and_then(|c| c.devices(&self.project_id));
        match copy {
            Some(d) if d.node() == self.device => d.loop_dev().into(),
            _ => self.device.clone(),
        }
    }
    pub(crate) fn token(&self) -> &FenceToken {
        &self.token
    }
    #[cfg(test)]
    pub(crate) fn for_test(
        data_disk: Arc<dyn DataDiskProvider>,
        lease: Arc<dyn Lease>,
        id: &str,
        token: FenceToken,
        launcher: Launcher,
    ) -> Self {
        Self {
            data_disk,
            lease,
            project_id: id.into(),
            token,
            device: PathBuf::new(),
            grown: false,
            launcher,
            armed: true,
        }
    }

    /// Success path: stop auto-releasing and hand back the token to record in
    /// `disk_tokens` (which the teardown/hibernate paths release).
    pub(crate) fn disarm(mut self) -> FenceToken {
        self.armed = false;
        self.token.clone()
    }

    /// The VM can't be proven dead, or its disk isn't written out: the disk stays attached and its
    /// lease taken. Record the token in `disk_tokens`, so that whoever proves the end later can
    /// release both.
    pub(crate) fn hold(self) -> FenceToken {
        error!(project = %self.project_id, "data disk kept: its last VM may still be writing, or its pages are");
        self.disarm()
    }

    /// Failure-path release: detach the disk + release the lease **awaited inline**,
    /// then disarm so the [`Drop`] backstop no-ops. Call this on every boot error path
    /// instead of leaning on Drop — Drop can only fire-and-forget (it's sync and can't
    /// block on a tokio runtime), so a re-fence landing before that spawned task ran
    /// would hit a transient, self-clearing `LeaseHeld`/`RwoUnsafe`. Awaiting here closes
    /// that window: the lease + holder are gone before the error returns to the caller.
    pub(crate) async fn release(mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        release_data_disk(
            &self.data_disk,
            &self.lease,
            &self.project_id,
            self.token.clone(),
        )
        .await;
    }
}

impl Drop for DiskLeaseGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // BACKSTOP ONLY. Normal boot-error paths call `release().await` (which awaits the
        // cleanup before returning); reaching Drop still armed means an unexpected drop —
        // a panic unwind or a future cancellation. Release fire-and-forget here: Drop is
        // sync and can't block on the runtime, and guard against being dropped outside a
        // runtime (e.g. during shutdown) so we never panic in Drop — the flock releases on
        // process exit anyway.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        warn!(project = %self.project_id, "data-disk boot guard dropped while armed (panic/cancel) — detaching + releasing lease");
        let (dd, ls, id, tok) = (
            self.data_disk.clone(),
            self.lease.clone(),
            self.project_id.clone(),
            self.token.clone(),
        );
        let launcher = self.launcher.clone();
        handle.spawn(async move {
            // The lease keeps every other boot of it out meanwhile.
            while let Err(e) = launcher.reap(&id).await {
                error!(vm = %id, error = %e, "data disk kept: its cancelled boot's VM may still be writing");
                tokio::time::sleep(REAP_AGAIN).await;
            }
            // It says why itself.
            while close_pin(&dd, &id).await.is_err() {
                tokio::time::sleep(REAP_AGAIN).await;
            }
            release_data_disk(&dd, &ls, &id, tok).await;
        });
    }
}

/// Acquire the data-disk lease + attach the disk **read-write-once**, fencing any
/// prior writer, and return an armed [`DiskLeaseGuard`]. After success the caller `disarm`s it.
///
/// Nothing of an earlier VM runs any more: [`crate::vm_end::clear_earlier`] came first. So whoever has the
/// disk is no VM of ours, and nothing is killed for it.
///
/// The caller holds the VM's lock and isn't dropped. Should it be after all (a panic), an attach begun
/// runs to its end in a task that owns the armed guard, and the lease is released only then: there is
/// never a second attach beside the first. The next boot waits for the lease, up to [`LEASE_WAIT`].
pub(crate) async fn fence_data_disk(
    data_disk: &Arc<dyn DataDiskProvider>,
    lease: &Arc<dyn Lease>,
    host_id: &str,
    project_id: &str,
    disk_mib: u64,
    launcher: &Launcher,
) -> Result<DiskLeaseGuard> {
    let asked = tokio::time::Instant::now();
    let token = loop {
        if let Some(copies) = data_disk.copies_of(project_id)
            && let Some((_, t)) = copies.leases().into_iter().find(|(id, _)| id == project_id)
            && let Some(t) = taken_over(lease.as_ref(), &t, || copies.take_lease(project_id)).await
        {
            break t;
        }
        match lease.acquire(project_id, host_id, DISK_LEASE_TTL).await {
            Ok(t) => break t,
            Err(SubstrateError::LeaseHeld { .. }) if asked.elapsed() < LEASE_WAIT => {
                tokio::time::sleep(LEASE_POLL).await
            }
            Err(e) => anyhow::bail!("lease acquire for {project_id}: {e}"),
        }
    };
    // Armed BEFORE the slow ensure/attach: any error or cancellation from here drops
    // the guard (which detaches + releases the lease) — no acquire→attach leak.
    let mut guard = DiskLeaseGuard {
        data_disk: data_disk.clone(),
        lease: lease.clone(),
        project_id: project_id.to_string(),
        token,
        device: PathBuf::new(),
        grown: false,
        launcher: launcher.clone(),
        armed: true,
    };
    let guard = tokio::spawn(async move {
        let (dd, id) = (guard.data_disk.clone(), guard.project_id.clone());
        let (device, ensured) = fence_attach(&dd, &id, guard.token(), disk_mib).await?;
        guard.device = device;
        guard.grown = ensured == Ensured::Grown;
        anyhow::Ok(guard)
    })
    .await??;
    if guard.grown {
        info!(project = %project_id, disk_mib, "grew data disk; the guest grows its fs at mount");
    }
    Ok(guard)
}

/// The lease `held` by a copy of the sleeping disk, which keeps it until it is renewed and `take` has it: a
/// caller dropped meanwhile loses nothing. `None` if it is no longer good, or somebody was first.
async fn taken_over(
    lease: &dyn Lease,
    held: &FenceToken,
    take: impl FnOnce() -> Option<FenceToken>,
) -> Option<FenceToken> {
    let renewed = lease.renew(held, DISK_LEASE_TTL).await.is_ok();
    let token = take()?;
    if !renewed {
        let _ = lease.release(&token).await;
        return None;
    }
    Some(token)
}

/// The attach waits until the disk's last user has let go, 10 s in all (LocalLoop's bound), then it is an
/// error.
pub(crate) async fn fence_attach(
    data_disk: &Arc<dyn DataDiskProvider>,
    project_id: &str,
    token: &FenceToken,
    disk_mib: u64,
) -> Result<(PathBuf, Ensured)> {
    // `ensure` is grow-or-create and NEVER shrinks, so a raised `[volumes].size` or `[database].size`
    // grows the disk on the next boot and a smaller value is a safe no-op (no data loss).
    // Runs before `attach_rwo`'s live-writer check, but a grow under a still-live prior writer
    // is harmless: its loop binding keeps the old capacity, and attach binds a fresh one.
    let ensured = data_disk
        .ensure(project_id, disk_mib * 1024 * 1024)
        .await
        .map_err(|e| anyhow::anyhow!("ensure data disk {project_id}: {e}"))?;
    let attached = data_disk.attach_rwo(project_id, token).await;
    let device = attached.map_err(|e| {
        if matches!(e, SubstrateError::DiskInUse { .. }) {
            // For the operator: a later request tries again, but only a person can end a process that
            // survives SIGKILL.
            error!(project = %project_id, error = %e, "data disk still in use; the project can't boot until its last user lets go");
        }
        anyhow::anyhow!("attach_rwo {project_id}: {e}")
    })?;
    Ok((device.path, ensured))
}

/// The VM of `id` is proven dead: write out and close what its disk is still held by, which
/// [`release_data_disk`] would otherwise do under its caller's lock. `Err` = not done yet, or not all of
/// it could be written: no snapshot of this VM is good, and the disk is kept until asked again.
pub(crate) async fn close_pin(data_disk: &Arc<dyn DataDiskProvider>, id: &str) -> Result<()> {
    let closed = data_disk.close_pin(id).await;
    // Logged here: that writes were lost is said once, and not every caller passes it on.
    closed.inspect_err(|e| error!(vm = %id, error = %e, "data disk not written out"))?;
    Ok(())
}

/// Release a project's data disk: detach the device + release the lease so another
/// host/boot can acquire without waiting out the TTL. Best-effort (teardown path).
pub(crate) async fn release_data_disk(
    data_disk: &Arc<dyn DataDiskProvider>,
    lease: &Arc<dyn Lease>,
    project_id: &str,
    token: FenceToken,
) {
    let _ = data_disk.detach(project_id).await;
    let token = match data_disk.copies_of(project_id) {
        Some(copies) => match copies.keep(project_id, token) {
            // The copy reads on, and whoever ends it releases the lease.
            None => return,
            Some(token) => {
                end_copy(copies, project_id).await;
                token
            }
        },
        None => token,
    };
    let _ = lease.release(&token).await;
}

/// The VM `vm` is the lock of is down, and its image is about to be read as a whole or to be another
/// file: end the copy that may read on, or the next boot would go on to that one's device, over the file
/// of before. A copy that is only being prepared is given up, and refuses another file by itself.
///
/// Runs to its end, and keeps the lock until then, even if the caller is dropped: the lease is in nobody's
/// hands but its own from the copy to the release, and lost with it no VM could have the disk.
pub(crate) async fn end_copy_for_good(
    platform: &Arc<tokio::sync::Mutex<PlatformState>>,
    vm: VmGuard,
) -> Result<VmGuard> {
    let platform = platform.clone();
    to_the_end(async move {
        let id = vm.id().to_string();
        let (copies, lease) = {
            let plat = platform.lock().await;
            (plat.data_disk.copies_of(&id).cloned(), plat.lease.clone())
        };
        let Some(copies) = copies else {
            return Ok(vm);
        };
        // Whatever comes of the rest, no copy has it any more that could renew or release it.
        let by_copy = copies.take_lease(&id);
        let ended = tokio::task::spawn_blocking(move || copies.end(&id)).await;
        if let Some(token) = by_copy {
            lease.release(&token).await?;
        }
        ended?.context("end the copy of its disk")?;
        Ok(vm)
    })
    .await
}

/// End the copy of a disk no VM has any more, so that nothing keeps a loop on it. A preparation goes on:
/// it has nothing yet that is in anybody's way. Best-effort, as the next attach does it again.
async fn end_copy(copies: &Copies, id: &str) {
    if copies.devices(id).is_none() {
        return;
    }
    let (copies, vm) = (copies.clone(), id.to_string());
    let ended = tokio::task::spawn_blocking(move || copies.end(&vm)).await;
    if let Ok(Err(e)) = ended {
        warn!(project = %id, error = %e, "the devices of a disk copy stay for now");
    }
}

#[cfg(test)]
mod onbox;

#[cfg(test)]
mod tests;

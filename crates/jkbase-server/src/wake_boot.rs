//! What a wake boots once it has the VM's disk: the snapshot it consumed, if that can be restored, or
//! else the current rootfs, cold.

use crate::agent_client::{resync_clock_agent, wait_for_agent};
use crate::rootfs_cas;
use crate::snapshot_single_use::{ConsumedSnapshot, RestorePlan};
use crate::tap::setup_tap;
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_launch::{Kind, Launcher};
use crate::vm_runtime::started;
use crate::wake::Restore;
use anyhow::{Context, Result, anyhow};
use jkbase_control::store::{Store, VmAllocation};
use jkbase_orch::vm::{VmConfig, VmInstance};
use std::path::Path;
use tracing::{info, warn};

pub(crate) struct WakeBoot<'a> {
    pub(crate) id: &'a str,
    pub(crate) slot: &'a VmAllocation,
    /// To boot cold, on the disk the wake has fenced. Nothing here fences it again, so that a restore
    /// that failed can't lock itself out of its own disk.
    pub(crate) config: &'a VmConfig,
    /// The hash of the rootfs in `config`.
    pub(crate) rootfs_hash: &'a str,
    pub(crate) cas_dir: &'a Path,
    pub(crate) launcher: &'a Launcher,
    pub(crate) store: &'a Store,
    /// What the VM's TAP is set up for. `None`: that failed, and it may be either.
    pub(crate) tap_for: Option<Kind>,
}

/// A VM whose agent answers.
pub(crate) struct Booted {
    pub(crate) vm: VmInstance,
    /// Of the rootfs it ACTUALLY runs, for its next snapshot's stamp.
    pub(crate) rootfs_hash: String,
    pub(crate) outcome: &'static str,
    /// It was restored from a snapshot of the earlier kind.
    pub(crate) of_earlier: bool,
}

impl Booted {
    pub(crate) fn is_restored(&self) -> bool {
        self.outcome == RESTORED
    }
}

const RESTORED: &str = "restored";

impl WakeBoot<'_> {
    /// An error means that no VM was booted, as far as it can be confirmed: the caller asks for the proof
    /// before it lets go of the disk.
    pub(crate) async fn run(&mut self, plan: &RestorePlan) -> Result<Booted> {
        let booted = match (&plan.consumed, &plan.restore) {
            (Some(snapshot), Some(restore)) => match self.restore(snapshot, restore).await {
                Ok(vm) => Booted {
                    vm,
                    rootfs_hash: restore.rootfs_hash.clone(),
                    outcome: RESTORED,
                    of_earlier: restore.kind == Kind::Earlier,
                },
                Err(outcome) => {
                    // P0-DISK: its Firecracker may have resumed the guest. It must be dead before the
                    // cold boot reopens the fenced disk, or the wake fails.
                    let dead = self.launcher.reap(self.id).await;
                    dead.map_err(|e| anyhow!("before a cold boot: {e}"))?;
                    self.cold(outcome).await?
                }
            },
            (consumed, _) => {
                info!(project = %self.id, reason = plan.outcome, "cold booting (no viable snapshot)");
                if let Some(consumed) = consumed {
                    consumed.remove_files().await;
                }
                self.cold(plan.outcome).await?
            }
        };
        // A restored snapshot resumes with its wall clock frozen at snapshot time, so
        // it lags by the whole hibernation; a cold boot's tsc clock is undisciplined.
        // Nudge the agent to re-read its KVM PTP reference and step CLOCK_REALTIME now,
        // so the first request after wake sees correct time instead of waiting for the
        // agent's periodic discipline tick. Best-effort — never fail a wake on this.
        resync_clock_agent(&self.slot.ip).await;
        Ok(booted)
    }

    /// Set the TAP up for `kind`, if it isn't.
    async fn tap_for(&mut self, kind: Kind) -> Result<()> {
        if self.tap_for == Some(kind) {
            return Ok(());
        }
        self.tap_for = None;
        setup_tap(&self.slot.tap_device, split_vm_id(self.id).1, kind).await?;
        self.tap_for = Some(kind);
        Ok(())
    }

    /// `Err`: the outcome of the cold boot that is to follow. The snapshot was consumed before, so later
    /// wakes cold-boot directly rather than repeating this ~10s+ cycle.
    async fn restore(
        &mut self,
        snapshot: &ConsumedSnapshot,
        restore: &Restore,
    ) -> Result<VmInstance, &'static str> {
        info!(project = %self.id, kind = ?restore.kind, "restoring from snapshot");
        let (state, mem) = (
            Path::new(&snapshot.meta().snapshot_path),
            Path::new(&snapshot.meta().mem_file_path),
        );
        // The rootfs it was taken on, which may not be the current one any more.
        let config = VmConfig {
            rootfs_path: rootfs_cas::blob_path(self.cas_dir, &restore.rootfs_hash),
            // And its size: by it the jail has room for the next one.
            vcpu_count: snapshot.meta().vcpu_count,
            mem_size_mib: snapshot.meta().mem_size_mib,
            ..self.config.clone()
        };
        let restored = async {
            self.tap_for(restore.kind).await?;
            let restore = (self.launcher).restore(self.id, &config, restore.kind, state, mem);
            started(self.launcher, self.id, restore).await
        };
        let restored = restored.await;
        // Loaded (Firecracker maps the mem file; unlinking it under the mapping is safe) or
        // failed: either way the consumed files are inert now.
        snapshot.remove_files().await;
        let mut vm = restored.map_err(|e| {
            warn!(project = %self.id, error = %format!("{e:#}"), "snapshot restore failed, cold booting");
            "restore_failed_coldboot"
        })?;
        if let Err(e) = wait_for_agent(&self.slot.ip).await {
            // The guest was resumed but its agent never came ready: a corrupt or wedged snapshot, or a
            // tenant pinned hostile RAM before the sleep.
            warn!(project = %self.id, error = %e, "restored VM agent not ready; reaping + cold booting");
            if let Err(e) = vm.stop().await {
                warn!(project = %self.id, error = %format!("{e:#}"), "restored VM not confirmed dead");
            }
            return Err("restore_ok_agent_fail_coldboot");
        }
        Ok(vm)
    }

    /// Boot the current rootfs.
    async fn cold(&mut self, outcome: &'static str) -> Result<Booted> {
        let (base, role) = split_vm_id(self.id);
        match role {
            VmRole::App | VmRole::Db => {}
            VmRole::Mail => self.store.mail_vm_starts_cold(base)?,
        }
        self.tap_for(self.launcher.starts_as(role)).await?;
        let start = self.launcher.start(self.id, self.config);
        let mut vm = started(self.launcher, self.id, start).await?;
        if let Err(e) = wait_for_agent(&self.slot.ip).await {
            // Dropped, it would be killed without anybody waiting for it, and the disk is let go next.
            return match vm.stop().await {
                Ok(()) => Err(e),
                Err(alive) => Err(e).context(format!("{alive:#}")),
            };
        }
        Ok(Booted {
            vm,
            rootfs_hash: self.rootfs_hash.to_string(),
            outcome,
            of_earlier: false,
        })
    }
}

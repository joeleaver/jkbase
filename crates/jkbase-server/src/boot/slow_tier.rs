//! Boot wiring of the slow storage tier's remote side (`slow_remote`): its config, the backup
//! keys it shares with the off-host backups, and its background passes.
//!
//! **One key set.** The service's remote readers and the control plane's `AppState.backup_keys`
//! (which the mover and release take theirs from) are both the backup job's own keys
//! ([`Offsite::keys`]): a data key the mover mints is wrapped for exactly the recovery key the
//! backup that confirms it uses. Main calls these in order: [`load`], [`service_tier`] (into
//! `spawn_storage`), [`install`], then [`stopped`] at shutdown; the boot tests call the same.

use anyhow::Result;
use jkbase_control::api::AppState;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::cli::Args;
use crate::objectstore_service::ObjectStoreService;
use crate::objectstore_service::slow::tier::SlowTier;
use crate::offsite::Offsite;
use crate::slow_remote::config::{self, SlowTargets};
use crate::slow_remote::runner::{self, Schedule};
use crate::slow_remote::stats::SlowStats;

/// The loaded slow-tier config, between boot steps.
pub(crate) struct SlowTierConfig {
    targets: Arc<SlowTargets>,
}

impl SlowTierConfig {
    /// Targets built elsewhere (tests: a plain-http fake the config would refuse).
    #[cfg(test)]
    pub(crate) fn from_targets(targets: SlowTargets) -> Self {
        Self {
            targets: Arc::new(targets),
        }
    }
}

/// `--slow-tier-config`, checked (`None`: the tier is off). A config that doesn't check out
/// stops the boot: a tier half-configured would leave uploads nowhere to go.
pub(crate) fn load(args: &Args) -> Result<Option<SlowTierConfig>> {
    let Some(path) = args.slow_tier_config.as_deref() else {
        info!("slow tier: off (no --slow-tier-config); STANDARD_IA objects stay on local disk");
        return Ok(None);
    };
    let targets = config::load(path, &args.domain)?;
    info!(targets = targets.targets().len(), "slow tier: configured");
    Ok(Some(SlowTierConfig {
        targets: Arc::new(targets),
    }))
}

/// The object-store service's tier: the targets and the backup job's keys.
pub(crate) fn service_tier(
    config: Option<&SlowTierConfig>,
    offsite: Option<&Offsite>,
) -> Option<SlowTier> {
    config.map(|c| SlowTier {
        targets: c.targets.clone(),
        keys: offsite.map(|o| o.keys().clone()),
        stats: Arc::new(SlowStats::default()),
    })
}

/// Install the backup job's keys as `AppState.backup_keys` (see the module docs) and start the
/// passes over `svc`'s tier with them, in one step, so the passes can't run on keys the control
/// plane doesn't hold. `None` if the tier is off. Without keys the passes that need them don't
/// start (logged once).
pub(crate) fn install(
    state: &mut AppState,
    offsite: Option<&Offsite>,
    svc: &Arc<ObjectStoreService>,
    schedule: Schedule,
    stop: CancellationToken,
) -> Option<JoinSet<()>> {
    state.backup_keys = offsite.map(|o| o.keys().clone());
    runner::spawn(svc.clone(), state.backup_keys.clone(), schedule, stop)
}

/// Longest a shutdown waits for the passes to end once `stop` is cancelled: a move in flight
/// gives up at once and only discards its pending rows (one index write).
const STOP_GRACE: Duration = Duration::from_secs(30);

/// Wait (at most [`STOP_GRACE`]) for passes [`install`] returned to end after their `stop`.
///
/// **Never unwinds.** Both the upgrade drain and the normal shutdown await this, and an unwind
/// on the upgrade path runs `PlatformState`'s destructors and SIGKILLs every tenant VM
/// (`shutdown.rs` guards its own step the same way). A pass that panicked, however long ago,
/// is drained here as a [`JoinError`](tokio::task::JoinError) and logged, never re-raised
/// (`JoinSet::join_all` would re-raise it).
pub(crate) async fn stopped(passes: Option<JoinSet<()>>) {
    let Some(mut passes) = passes else {
        return;
    };
    let drain = async {
        while let Some(res) = passes.join_next().await {
            if let Err(e) = res {
                tracing::error!(error = %e, "slow tier: a pass ended abnormally (drained at shutdown)");
            }
        }
    };
    if tokio::time::timeout(STOP_GRACE, drain).await.is_err() {
        tracing::warn!("slow tier: passes still running at shutdown; abandoned");
    }
}

#[cfg(test)]
#[path = "slow_tier_tests.rs"]
mod tests;

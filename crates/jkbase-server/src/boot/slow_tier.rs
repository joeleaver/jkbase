//! Boot wiring of the off-host backups and the slow storage tier's remote side (`slow_remote`):
//! their configs, the backup keys they share, and the tier's background passes.
//!
//! **One key set.** The service's remote readers and the control plane's `AppState.backup_keys`
//! (which the mover and release take theirs from) are both the backup job's own keys
//! ([`Offsite::keys`]): a data key the mover mints is wrapped for exactly the recovery key the
//! backup that confirms it uses.
//!
//! **One path, main's and the tests'.** Main loads a [`Wiring`] and threads it through boot:
//! [`Wiring::load`], [`Wiring::storage_service`] (inside `spawn_storage`), [`Wiring::install`],
//! then [`Wiring::into_offsite`] for the database backups, and [`stopped`] at shutdown. Nothing
//! in between takes an `Option` main could get wrong; the boot tests run the same methods.

use anyhow::Result;
use jkbase_control::api::{AppState, LayerCaches};
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::Store;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::cli::Args;
use crate::objectstore_service::ObjectStoreService;
use crate::objectstore_service::slow::tier::SlowTier;
use crate::offsite::{self, Offsite};
use crate::slow_remote::config::{self, SlowTargets};
use crate::slow_remote::runner::{self, Schedule};
use crate::slow_remote::stats::SlowStats;

/// The loaded slow-tier config.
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
fn load_slow(args: &Args) -> Result<Option<SlowTierConfig>> {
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

/// The off-host backups and the slow tier, between boot steps (see the module docs).
pub(crate) struct Wiring {
    offsite: Option<Offsite>,
    slow: Option<SlowTierConfig>,
}

impl Wiring {
    /// `--backup-config` (starting the backup job) and `--slow-tier-config`, checked now so a
    /// bad config stops the boot early.
    pub(crate) fn load(args: &Args, store: &Store) -> Result<Self> {
        let offsite = offsite::start(args.backup_config.as_deref(), &args.domain, store)?;
        let slow = load_slow(args)?;
        Ok(Self { offsite, slow })
    }

    /// Parts built elsewhere (tests: a slow config [`load`](Self::load) would refuse).
    #[cfg(test)]
    pub(crate) fn from_parts(offsite: Option<Offsite>, slow: Option<SlowTierConfig>) -> Self {
        Self { offsite, slow }
    }

    /// The object-store service's tier: the targets and the backup job's keys.
    fn service_tier(&self) -> Option<SlowTier> {
        self.slow.as_ref().map(|c| SlowTier {
            targets: c.targets.clone(),
            keys: self.offsite.as_ref().map(|o| o.keys().clone()),
            stats: Arc::new(SlowStats::default()),
        })
    }

    /// The object-store service as boot builds it, with this tier.
    pub(crate) fn storage_service(
        &self,
        domain: &str,
        data_dir: PathBuf,
        store: &Store,
        gates: Arc<ProjectWriteGates>,
        layer_caches: Option<Arc<dyn LayerCaches>>,
    ) -> Arc<ObjectStoreService> {
        super::services::storage_service(
            domain,
            data_dir,
            store,
            gates,
            layer_caches,
            self.service_tier(),
        )
    }

    /// Install the backup job's keys as `AppState.backup_keys` (see the module docs), hand the
    /// job `svc` for its local-files passes, and start the passes over `svc`'s tier with the
    /// keys, in one step, so no pass can run on keys the control plane doesn't hold. `None` if
    /// the tier is off. Without keys the passes that need them don't start (logged once).
    pub(crate) fn install(
        &self,
        state: &mut AppState,
        svc: &Arc<ObjectStoreService>,
        schedule: Schedule,
        stop: CancellationToken,
    ) -> Option<JoinSet<()>> {
        state.backup_keys = self.offsite.as_ref().map(|o| o.keys().clone());
        state.backup_board = self.offsite.as_ref().map(|o| o.board().clone());
        if let Some(o) = &self.offsite {
            o.serve_files(svc.clone());
        }
        if let Some(why) = self.unreadable_why() {
            tokio::spawn(report_unreadable(svc.clone(), why));
        }
        runner::spawn(svc.clone(), state.backup_keys.clone(), schedule, stop)
    }

    /// Why objects already moved can't be read back this boot, if they can't.
    fn unreadable_why(&self) -> Option<&'static str> {
        match (&self.slow, &self.offsite) {
            (None, _) => Some("no --slow-tier-config"),
            (Some(_), None) => Some("no --backup-config (no keys to open the copies)"),
            (Some(_), Some(_)) => None,
        }
    }

    /// The backup job, for the database backups' wiring.
    pub(crate) fn into_offsite(self) -> Option<Offsite> {
        self.offsite
    }
}

/// Booted without the slow tier's config or its keys: objects moved by an earlier boot are not
/// lost (their copies are intact) but each read of one answers 500. Not a boot failure (an
/// operator may mean it, and every other object still serves), but it must be loud: logged at
/// `error` with how many.
async fn report_unreadable(svc: Arc<ObjectStoreService>, why: &'static str) {
    match moved_objects(&svc).await {
        Ok((0, _)) => {}
        Ok((objects, projects)) => tracing::error!(
            objects,
            projects,
            "slow tier: {why}, but {objects} objects of {projects} projects were already moved to \
             the provider; they are UNREADABLE (each read answers 500) until the slow tier and \
             its keys are configured again. Their copies are intact."
        ),
        Err(e) => tracing::error!(error = %e, "slow tier: {why}; whether objects were already \
            moved (and are now unreadable) couldn't be counted"),
    }
}

/// Objects already moved to the provider, and how many projects hold them: only a project with
/// a data key can have one (it is minted before anything moves), and each such store's tier
/// totals are O(1). A project being deleted is skipped (its objects are going anyway).
pub(super) async fn moved_objects(svc: &ObjectStoreService) -> Result<(u64, usize)> {
    let (mut objects, mut projects) = (0, 0);
    for pid in svc.control().projects_with_data_keys()? {
        let Some(_gate) = svc.gates().try_enter(&pid) else {
            continue;
        };
        let Some(store) = svc.pass_store(&pid).await? else {
            continue;
        };
        let usage = store.tier_usage().await;
        svc.close_store(store).await;
        let u = usage?;
        let moved = u.slow_objects.saturating_sub(u.slow_pending_objects);
        if moved > 0 {
            objects += moved;
            projects += 1;
        }
    }
    Ok((objects, projects))
}

/// Longest a shutdown waits for the passes to end once `stop` is cancelled: a move in flight
/// gives up at once and only discards its pending rows (one index write).
const STOP_GRACE: Duration = Duration::from_secs(30);

/// Wait (at most [`STOP_GRACE`]) for passes [`Wiring::install`] returned to end after their `stop`.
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

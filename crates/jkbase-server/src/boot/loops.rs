//! The background loops: log shipping, nightly DB backups, idle hibernation, scheduled
//! functions, metering and project-delete cleanup retries.

use super::Planes;
use crate::cli::Args;
use crate::db_backup_check;
use crate::db_backup_loop::{db_backup_nightly_loop, db_backup_retry_loop};
use crate::db_ops::DbBackupCtx;
use crate::earlier_moves::{self, Mover};
use crate::files_limits;
use crate::idle::idle_detection_loop;
use crate::keep_warm::held_awake;
use crate::log_shipper::log_shipper_loop;
use crate::metering_loop::{SentByProxy, metering_loop};
use crate::scheduler::scheduler_loop;
use jkbase_control::api::{AppState, retry_pending_project_deletes};
use jkbase_proxy::ActivityTracker;
use jkbase_proxy::db_relay::DbRelayRegistry;
use jkbase_proxy::l4_plane::L4Plane;
use jkbase_proxy::mail_ports::sessions::MailSessions;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info};

/// Who counts the live connections that keep a VM awake.
pub(crate) struct Connections {
    pub(crate) db_relays: Arc<DbRelayRegistry>,
    pub(crate) l4_plane: Arc<L4Plane>,
    pub(crate) mail: Arc<MailSessions>,
}

pub(crate) fn spawn_loops(
    args: &Args,
    planes: &Planes,
    activity_tracker: &ActivityTracker,
    db_backup_ctx: &DbBackupCtx,
    live: Connections,
    sent: SentByProxy,
) -> Mover {
    // What the operator set for single projects at the files address, told again every few
    // seconds.
    if let Some(files) = sent.files_address.clone() {
        tokio::spawn(files_limits::run(db_backup_ctx.store.clone(), files));
    }

    // Spawn log shipper loop (pulls guest logs into the persistent store)
    tokio::spawn(log_shipper_loop(
        planes.platform.clone(),
        planes.shipper.clone(),
    ));

    // Gives the slots of VMs that are gone out again, once nothing on the host is tied to them.
    tokio::spawn(crate::slot_release::run(planes.platform.clone()));

    // Nightly automatic managed-DB backups ([RB12]), and the retries of failed ones.
    tokio::spawn(db_backup_nightly_loop(db_backup_ctx.clone()));
    tokio::spawn(db_backup_retry_loop(db_backup_ctx.clone()));
    // And whether those kept here are still what was stored.
    let (store, files) = (db_backup_ctx.store.clone(), db_backup_ctx.backups.clone());
    if let Err(e) = db_backup_check::start(store, files) {
        error!(error = %e, "db backups are not checked: no thread");
    }

    let (db, l4, mail) = (
        live.db_relays.clone(),
        live.l4_plane.clone(),
        live.mail.clone(),
    );
    let held = move |vm_id: &str| held_awake(vm_id, Some(&db), Some(&l4), Some(&mail));
    // Whether or not idle VMs are put to sleep.
    let earlier = earlier_moves::start(planes, activity_tracker, Arc::new(held.clone()));

    // Spawn idle detection loop
    if args.idle_timeout_secs > 0 {
        let idle_timeout = Duration::from_secs(args.idle_timeout_secs);
        info!(
            timeout_secs = args.idle_timeout_secs,
            "idle detection enabled"
        );
        tokio::spawn(idle_detection_loop(
            planes.platform.clone(),
            planes.routing.clone(),
            activity_tracker.clone(),
            idle_timeout,
            planes.shipper.clone(),
            held,
        ));
    }

    // Spawn the scheduled-functions loop (host-driven cron). Reads the durable
    // SCHEDULES registry each tick, wakes + invokes due functions.
    tokio::spawn(scheduler_loop(
        planes.platform.clone(),
        planes.routing.clone(),
        planes.domains.clone(),
        planes.shipper.clone(),
        activity_tracker.clone(),
    ));

    // Spawn the metering + quota-enforcement loop. Samples per-project CPU,
    // bandwidth (the TAPs, plus what the proxy served itself), and storage into hourly rollup
    // buckets and hibernates + blocks projects that exceed their monthly bandwidth cap.
    tokio::spawn(metering_loop(
        planes.platform.clone(),
        planes.routing.clone(),
        planes.shipper.clone(),
        Some(live.db_relays),
        Some(live.l4_plane),
        sent,
        live.mail,
    ));
    earlier
}

/// How often a tombstoned project's failed cleanup is retried.
const PROJECT_DELETE_RETRY_EVERY: Duration = Duration::from_secs(5 * 60);

/// Retry every unfinished project delete now (boot), then on a timer. A tombstoned id can't be
/// re-registered until its cleanup succeeds, so a failure is never silently forgotten: each
/// round logs what is still pending (the per-step errors are logged by the cleanup itself).
pub(crate) fn spawn_project_delete_retry_loop(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(PROJECT_DELETE_RETRY_EVERY);
        loop {
            tick.tick().await; // the first tick is immediate
            let remaining = retry_pending_project_deletes(&state).await;
            if remaining > 0 {
                tracing::error!(
                    remaining,
                    "project deletes still pending cleanup; their ids stay reserved"
                );
            }
        }
    });
}

//! Idle hibernation: the loop that hibernates a project once neither HTTP activity, a live
//! managed-DB relay nor an established L4 flow has touched it for the idle timeout.

use crate::hibernate::{Why, hibernate_project};
use crate::keep_warm::held_awake;
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::sleeps::ready_to_sleep;
use jkbase_proxy::ActivityTracker;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::info;

pub(crate) async fn idle_detection_loop(
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    activity: ActivityTracker,
    idle_timeout: Duration,
    shipper: Arc<LogShipper>,
    db_registry: Option<Arc<jkbase_proxy::db_relay::DbRelayRegistry>>,
    // The L4 plane contributes its OWN keep-warm signals (an established-flow gauge + an
    // un-throttled last-datagram clock), read here and ANDed into `should_hibernate` — NEVER
    // written back into the shared `activity` tracker, which would back-date another plane's
    // hibernate clock and snapshot an HTTP/DB-active project mid-serve (§3(d) mechanics H5).
    l4_plane: Option<Arc<jkbase_proxy::l4_plane::L4Plane>>,
) {
    let check_interval = Duration::from_secs(60);

    loop {
        tokio::time::sleep(check_interval).await;

        // Seed a baseline for any Running VM the proxy hasn't tracked. Activity is
        // only recorded on proxy requests, so a project that receives none — e.g. a
        // cron-only function project, woken host->agent — would otherwise never be a
        // hibernation candidate and never scale to zero. Seeding `now` gives it an
        // idle clock that ages out after `idle_timeout` of no further activity.
        {
            let running: Vec<String> = {
                let plat = platform.lock().await;
                plat.vm_states
                    .iter()
                    .filter(|(_, s)| **s == VmLifecycle::Running)
                    .map(|(id, _)| id.clone())
                    .collect()
            };
            let mut tracker = activity.write().await;
            let now = Instant::now();
            for id in running {
                tracker.entry(id).or_insert(now);
            }
        }

        let candidates: Vec<String> = {
            let tracker = activity.read().await;
            let now = Instant::now();
            tracker
                .iter()
                .filter(|(_, last)| now.duration_since(**last) > idle_timeout)
                .map(|(id, _)| id.clone())
                .collect()
        };

        for project_id in candidates {
            let should_hibernate = {
                let plat = platform.lock().await;
                plat.vm_states.get(&project_id) == Some(&VmLifecycle::Running)
            }
            // Nor while something live but silent holds it (see [`held_awake`]). The L4 half is only
            // read, never written back: back-dating the shared ActivityTracker would hibernate a
            // project another plane is serving.
            && !held_awake(&project_id, db_registry.as_ref(), l4_plane.as_ref());

            if should_hibernate {
                // While it still runs and serves, so nobody waits for this.
                if !ready_to_sleep(&platform, &project_id).await {
                    // Not again right away, on a disk that has enough to do.
                    activity.write().await.remove(&project_id);
                    continue;
                }
                // That may have taken a while, as may the VMs before this one.
                let used = activity.read().await.get(&project_id).copied();
                if used.is_some_and(|at| at.elapsed() <= idle_timeout) {
                    continue;
                }
                info!(project = %project_id, "idle timeout, hibernating");
                if let Err(e) = hibernate_project(
                    &project_id,
                    platform.clone(),
                    routing.clone(),
                    shipper.clone(),
                    Why::Idle {
                        db_relays: db_registry.as_ref(),
                        l4_plane: l4_plane.as_ref(),
                    },
                )
                .await
                {
                    tracing::error!(project = %project_id, error = %e, "failed to hibernate");
                }

                let mut tracker = activity.write().await;
                tracker.remove(&project_id);
            }
        }
    }
}

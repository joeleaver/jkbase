//! Idle hibernation: the loop that hibernates a project once neither HTTP activity, a live
//! managed-DB relay, an established L4 flow nor a mail session has touched it for the idle timeout.

use crate::earlier_moves;
use crate::hibernate::{Why, hibernate_if_free};
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::sleeps::ready_to_sleep;
use crate::vm_identity::split_vm_id;
use jkbase_proxy::ActivityTracker;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::info;

/// An idle clock for each VM that runs, from now unless it has one, and none for any other. A stamp
/// from before a VM stopped would put it to sleep right after its next boot, before anyone uses it.
///
/// One that is `held` is used now: nobody else stamps the clock of, say, a game server, which would be
/// out of use the moment its last player leaves.
fn set_clocks(
    tracker: &mut HashMap<String, Instant>,
    running: HashSet<String>,
    held: impl Fn(&str) -> bool,
) {
    tracker.retain(|id, _| running.contains(id));
    let now = Instant::now();
    for id in running {
        if held(&id) {
            tracker.insert(id, now);
        } else {
            tracker.entry(id).or_insert(now);
        }
    }
}

/// Whether nobody used `id` for `timeout`. One whose clock is being written right now is in use.
fn is_quiet(activity: &ActivityTracker, id: &str, timeout: Duration) -> bool {
    let Ok(tracker) = activity.try_read() else {
        return false;
    };
    tracker.get(id).is_some_and(|at| at.elapsed() > timeout)
}

pub(crate) async fn idle_detection_loop(
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    activity: ActivityTracker,
    idle_timeout: Duration,
    shipper: Arc<LogShipper>,
    // [`crate::keep_warm::held_awake`] over the planes that run: whether something live but silent
    // holds a VM. It starts the VM's clock anew, with this moment: never with the connection's own last
    // byte, which would back-date another plane's stamp and snapshot an HTTP/DB-active project
    // mid-serve (§3(d) mechanics H5).
    held: impl Fn(&str) -> bool + Send + Sync,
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
            let running: HashSet<String> = {
                let plat = platform.lock().await;
                plat.vm_states
                    .iter()
                    .filter(|(_, s)| **s == VmLifecycle::Running)
                    .map(|(id, _)| id.clone())
                    .collect()
            };
            set_clocks(&mut *activity.write().await, running, &held);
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
                    // Nothing below is for free.
                    && earlier_moves::kept_awake(&plat, &project_id).is_none()
                    // Its VMs may not answer yet. Next time.
                    && !plat.deploying.contains(split_vm_id(&project_id).0)
            }
            // Nor while something live but silent holds it.
            && !crate::mail_vm::never_idle(&project_id)
            && !held(&project_id);

            if should_hibernate {
                // While it still runs and serves, so nobody waits for this.
                if !ready_to_sleep(&platform, &project_id).await {
                    // Not again right away, on a disk that has enough to do.
                    activity.write().await.remove(&project_id);
                    continue;
                }
                // That may have taken a while, as may the VMs before this one.
                if !is_quiet(&activity, &project_id, idle_timeout) {
                    continue;
                }
                info!(project = %project_id, "idle timeout, hibernating");
                let used = |id: &str| held(id) || !is_quiet(&activity, id, idle_timeout);
                let why = Why::Idle { held: &used };
                let free = hibernate_if_free(&project_id, &platform, &routing, &shipper, why).await;
                if !free {
                    // Its idle clock stands: a candidate again next time.
                    continue;
                }
                // Nor does nobody using it change by a flush that wasn't confirmed.
                let plat = platform.lock().await;
                let of = plat.vm_incarnations.current(&project_id);
                if plat.flush_tries.count(&project_id, of) > 0 {
                    continue;
                }
                drop(plat);

                let mut tracker = activity.write().await;
                tracker.remove(&project_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vm_that_slept_starts_with_a_new_idle_clock() {
        let long_ago = Instant::now() - Duration::from_secs(3600);
        let mut tracker: HashMap<_, _> = ["asleep", "runs"]
            .map(|id| (id.to_string(), long_ago))
            .into();
        let (runs, nobody) = (
            || HashSet::from(["runs".into(), "new".into()]),
            |_: &str| false,
        );
        set_clocks(&mut tracker, runs(), nobody);
        assert_eq!(tracker["runs"], long_ago, "still idle since then");
        assert!(!tracker.contains_key("asleep"));
        assert!(tracker["new"] > long_ago);
        set_clocks(&mut tracker, runs(), |id| id == "runs");
        assert!(tracker["runs"] > long_ago, "held, so used just now");
        set_clocks(&mut tracker, HashSet::from(["asleep".into()]), nobody);
        assert!(tracker["asleep"] > long_ago);
    }
}

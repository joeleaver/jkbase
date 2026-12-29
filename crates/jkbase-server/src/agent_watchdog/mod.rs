//! Agent watchdog: notice a Running VM whose guest agent stopped answering, record why, and
//! restart it.
//!
//! On 2026-12-11 pimble's agent stopped accepting at ~07:49 while its VM stayed up (the guest
//! kernel still answered ping, vCPUs idle). Nothing on the host looked at a Running VM's agent
//! unless a request came in, so the site stayed down until a manual `jkbase restart` at 15:15 —
//! which also overwrote the only evidence. This loop probes every Running VM's `/_jkbase/health`
//! (bounded, see [`probe`]); after [`decide::MISSES_TO_ACT`] consecutive misses it writes a
//! host-side report ([`diagnostics`]) and restarts the project through the same gated path as
//! `jkbase restart` ([`jkbase_control::api::restart_unresponsive`]), backing off if the new VM
//! wedges too, and starting at most [`RESTARTS_PER_ROUND`] per probe round if many wedge at once.

mod decide;
pub(crate) mod diagnostics;
pub(crate) mod probe;
#[cfg(test)]
mod tests;

use crate::platform::{PlatformState, RUNTIME_CGROUP_PARENT, VmLifecycle};
use crate::vm_identity;
use decide::{Tracker, Verdict};
use jkbase_common::vm_paths;
use jkbase_control::api::{AppState, restart_unresponsive};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{error, info, warn};

/// How often every Running VM's agent is probed.
pub(crate) const PROBE_EVERY: Duration = Duration::from_secs(30);
/// A VM's first probe waits this long after the watchdog first sees it Running, so a cold boot
/// (agent not yet listening) is never counted as a miss.
const BOOT_GRACE: Duration = Duration::from_secs(60);
/// Restarts started per probe round. Tenants choose when their apps wedge: a hundred at once must
/// not mean a hundred cold boots at once. The rest wait for the next rounds, those restarted most
/// often last, so apps that keep wedging don't hold up one that never did before.
const RESTARTS_PER_ROUND: usize = 4;
/// Probe lines kept per VM for its report.
const HISTORY: usize = 8;

/// One Running VM as the watchdog sees it, read under the platform lock.
struct Target {
    id: String,
    ip: String,
    incarnation: u64,
    fc_pid: Option<u32>,
    console_log: PathBuf,
}

/// What the watchdog sees of the host, and does to it.
trait Host {
    /// The VMs to watch.
    async fn running(&self) -> Vec<Target>;
    async fn probe(&self, t: &Target) -> probe::ProbeOutcome;
    /// Record why `t` doesn't answer.
    async fn report(&self, t: &Target, probes: &[String]);
    /// Whether the VM probed is still the id's live, Running incarnation.
    async fn still_current(&self, t: &Target) -> bool;
    /// Start restarting `id`, without waiting for it: a restart can take minutes (the deploy
    /// callback), and the other VMs must keep being probed meanwhile.
    fn restart(&self, id: &str);
}

/// The real one.
struct Production {
    platform: Arc<Mutex<PlatformState>>,
    control: Arc<AppState>,
    data_dir: PathBuf,
}

impl Host for Production {
    async fn running(&self) -> Vec<Target> {
        running_targets(&self.platform, &self.data_dir).await
    }

    async fn probe(&self, t: &Target) -> probe::ProbeOutcome {
        probe::probe(&t.ip, 80).await
    }

    async fn report(&self, t: &Target, probes: &[String]) {
        report(&self.data_dir.join("diagnostics"), t, probes).await;
    }

    async fn still_current(&self, t: &Target) -> bool {
        let plat = self.platform.lock().await;
        plat.vm_states.get(&t.id) == Some(&VmLifecycle::Running)
            && plat.vm_incarnations.is_current(&t.id, t.incarnation)
    }

    fn restart(&self, id: &str) {
        let (control, id) = (self.control.clone(), id.to_string());
        tokio::spawn(async move { restart(&control, &id).await });
    }
}

pub(crate) fn spawn(platform: Arc<Mutex<PlatformState>>, control: Arc<AppState>) {
    tokio::spawn(async move {
        let data_dir = platform.lock().await.data_dir.clone();
        info!(every_secs = PROBE_EVERY.as_secs(), "agent watchdog enabled");
        watchdog_loop(&Production { platform, control, data_dir }).await
    });
}

async fn watchdog_loop(host: &impl Host) {
    let mut tracker = Tracker::default();
    let mut first_seen: HashMap<(String, u64), Instant> = HashMap::new();
    let mut history: HashMap<String, VecDeque<String>> = HashMap::new();
    let mut tick = tokio::time::interval(PROBE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let targets = host.running().await;
        let now = Instant::now();
        tracker.retain_vms(&|id| targets.iter().any(|t| t.id == id));
        first_seen.retain(|(id, inc), _| targets.iter().any(|t| t.id == *id && t.incarnation == *inc));
        history.retain(|id, _| targets.iter().any(|t| t.id == *id));
        let due: Vec<&Target> = targets
            .iter()
            .filter(|t| {
                let seen = *first_seen.entry((t.id.clone(), t.incarnation)).or_insert(now);
                now.duration_since(seen) >= BOOT_GRACE
            })
            .collect();

        // Probe concurrently: one wedged VM's budget must not delay the others'.
        let outcomes = futures_util::future::join_all(due.iter().map(|t| host.probe(t))).await;

        let mut to_restart: Vec<&Target> = Vec::new();
        for (t, outcome) in due.into_iter().zip(outcomes) {
            let lines = history.entry(t.id.clone()).or_default();
            if lines.len() == HISTORY {
                lines.pop_front();
            }
            lines.push_back(format!("at {}: {outcome}", crate::platform::unix_now()));
            match tracker.observe(&t.id, t.incarnation, outcome.answered(), Instant::now()) {
                Verdict::Wait => {
                    if !outcome.answered() {
                        warn!(project = %t.id, outcome = %outcome, "agent missed a health probe");
                    }
                }
                Verdict::HoldOff { until } => {
                    host.report(t, lines.make_contiguous()).await;
                    let secs = until.saturating_duration_since(Instant::now()).as_secs();
                    error!(
                        project = %t.id,
                        retry_in_secs = secs,
                        "agent is not answering again soon after a watchdog restart; holding off"
                    );
                }
                Verdict::Restart => to_restart.push(t),
            }
        }

        to_restart.sort_by_key(|t| tracker.streak(&t.id));
        let mut started = 0;
        for t in to_restart {
            if started == RESTARTS_PER_ROUND {
                // Its misses stand: still silent, it is up again next round.
                warn!(project = %t.id, "agent is not answering; its restart waits for others");
                continue;
            }
            if let Some(lines) = history.get_mut(&t.id) {
                host.report(t, lines.make_contiguous()).await;
            }
            if !host.still_current(t).await {
                continue; // replaced while we looked (redeploy/wake/hibernate): not ours
            }
            started += 1;
            // Before it is under way: this holds the project off until the backoff passes.
            tracker.restarted(&t.id, Instant::now());
            history.remove(&t.id);
            host.restart(&t.id);
        }
    }
}

/// Every Running VM the watchdog may restart that has an allocated IP.
async fn running_targets(platform: &Arc<Mutex<PlatformState>>, data_dir: &std::path::Path) -> Vec<Target> {
    let plat = platform.lock().await;
    plat.vm_states
        .iter()
        .filter(|(id, s)| **s == VmLifecycle::Running && vm_identity::restarted_by_watchdog(vm_identity::split_vm_id(id).1))
        .filter_map(|(id, _)| {
            let incarnation = plat.vm_incarnations.current(id)?;
            let ip = plat.store.get_vm_allocation(id).ok().flatten()?.ip;
            Some(Target {
                id: id.clone(),
                ip,
                incarnation,
                fc_pid: plat.vms.get(id).and_then(|vm| vm.pid()),
                console_log: vm_paths::run(data_dir, id).join(id).join("console.log"),
            })
        })
        .collect()
}

async fn report(dir: &std::path::Path, t: &Target, probes: &[String]) {
    let subject = diagnostics::Subject {
        id: &t.id,
        ip: &t.ip,
        fc_pid: t.fc_pid,
        cgroup: PathBuf::from(RUNTIME_CGROUP_PARENT).join(&t.id),
        console_log: t.console_log.clone(),
        probes,
    };
    match diagnostics::record(dir, &subject).await {
        Ok((path, summary)) => error!(
            project = %t.id,
            report = %path.display(),
            "agent stopped answering: {summary}"
        ),
        Err(e) => error!(project = %t.id, error = %e, "agent stopped answering; writing its report failed"),
    }
}

async fn restart(control: &Arc<AppState>, id: &str) {
    warn!(project = %id, "restarting a VM whose agent stopped answering");
    match restart_unresponsive(control, id).await {
        Ok(version) => info!(project = %id, version, "watchdog restart done"),
        Err(e) => error!(project = %id, error = %e, "watchdog restart refused or failed"),
    }
}

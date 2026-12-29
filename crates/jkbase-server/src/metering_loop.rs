//! The metering + quota-enforcement loop: samples per-project CPU, bandwidth and storage into
//! hourly rollup buckets (host-side reads only, see [`crate::metering`]), then has
//! [`crate::bandwidth_cap`] block and put to sleep the projects over their monthly cap.

use crate::bandwidth_cap::{Clients, enforce_bandwidth_caps};
use crate::hibernate::{Why, hibernate_if_free, hibernate_project};
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::project_facts::db_reach_target_vm;
use crate::vm_identity::VmRole;
use crate::vm_lock::lock_vm;
use crate::{metering, vm_identity};
use jkbase_control::store::{UnsavedUsage, UsageRound, UsageSample};
use jkbase_pace::blocking::off_the_runtime;
use jkbase_proxy::db_relay::DbRelayRegistry;
use jkbase_proxy::edge::StaticEdge;
use jkbase_proxy::files::FilesAddress;
use jkbase_proxy::l4_plane::L4Plane;
use jkbase_proxy::mail_ports::sessions::MailSessions;
use jkbase_proxy::storage::StorageDownloads;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::info;

/// Sample interval. Coarse — usage is billed over hours, not seconds.
pub(crate) const METERING_TICK: Duration = Duration::from_secs(60);

/// How long the kill switch queues for a busy VM: past the next tick, which queues anew.
const SUSPECT_WAIT: Duration = Duration::from_secs(2 * METERING_TICK.as_secs());

/// Keep ~3 months of hourly buckets; prune older so month-to-date is never lost.
pub(crate) const USAGE_RETENTION_SECS: u64 = 90 * 86400;

/// Who sends visitors a project's bytes without its VM: they never cross a TAP, so their meters are
/// drained into the same rollups each tick.
pub(crate) struct SentByProxy {
    /// Its compare-mode outcomes are logged per tick, too.
    pub(crate) static_edge: Option<StaticEdge>,
    pub(crate) files_address: Option<FilesAddress>,
    /// Kept as a figure of its own, not part of the bandwidth the cap is held against.
    pub(crate) storage_downloads: StorageDownloads,
}

/// The L4 kill switch: stop the VM of `base`, whose traffic looks like a reflection, as the bandwidth
/// cap stops one, at once if it is free or falling asleep.
///
/// The cap leaves a busy one for a later tick, since its block refuses the next wake and deploy. There
/// is no block here, and a VM restarted in a loop is busy at every tick. So a task of its own queues
/// for it, and has it before the next restart does, unless it isn't `suspected` any more by then.
async fn stop_suspected(
    base: String,
    suspected: impl Fn(&str) -> bool + Send + 'static,
    platform: &Arc<Mutex<PlatformState>>,
    routing: &jkbase_proxy::RoutingTable,
    shipper: &Arc<LogShipper>,
) {
    tracing::warn!(project = %base, "l4 reflection kill-switch: high-ratio/high-entropy flows; its VM must stop");
    if hibernate_if_free(&base, platform, routing, shipper, Why::MustStop).await {
        return;
    }
    let (platform, routing, shipper) = (platform.clone(), routing.clone(), shipper.clone());
    tokio::spawn(async move {
        if let Some(vm) = lock_vm(&platform, &base, SUSPECT_WAIT).await
            && suspected(&base)
        {
            hibernate_project(&vm, &platform, &routing, &shipper, Why::MustStop).await;
        }
    });
}

/// Add what the static edge served (per project: request bytes in, response bytes out) to the
/// TAP deltas. The edge counts only what it answered itself, which never crossed the TAP, so
/// each byte is counted once.
fn add_edge_bytes(bw: &mut HashMap<String, (u64, u64)>, edge: HashMap<String, (u64, u64)>) {
    for (id, (rx, tx)) in edge {
        let e = bw.entry(id).or_default();
        e.0 = e.0.saturating_add(rx);
        e.1 = e.1.saturating_add(tx);
    }
}

/// The rows whose VM a managed-DB reach-plane relay holds warm (`conn_count > 0`): they accrue
/// DB-attributable warm-seconds. That is the resource an idle external DB connection consumes (the VM
/// would otherwise hibernate), so it's metered (billable), complementing the per-tenant warm-VM cap
/// enforced at relay registration.
///
/// Relays are keyed by the BASE project, and the warm VM is the reach TARGET (the DB VM when
/// dedicated, else the app VM): only it, never both, so a dedicated project isn't double-billed. The
/// in-VM app->DB path never registers a relay, so it's not double-counted here.
fn rows_held_warm(
    relays: Option<&DbRelayRegistry>,
    running: &[(String, u32)],
    data_dir: &Path,
) -> HashSet<String> {
    let Some(relays) = relays else {
        return HashSet::new();
    };
    let held = |id: &str| {
        let (base, role) = vm_identity::split_vm_id(id);
        match role {
            VmRole::App | VmRole::Db => {
                relays.conn_count(base) > 0 && id == db_reach_target_vm(data_dir, base)
            }
            VmRole::Mail => false,
        }
    };
    let running = running.iter().map(|(id, _)| id);
    running.filter(|id| held(id)).cloned().collect()
}

/// Host-side metering + quota enforcement. Each tick: sample per-project CPU
/// (/proc), bandwidth (TAP /sys, delta-accumulated), and storage (on-disk), roll
/// them into the current hour bucket, then enforce the monthly bandwidth cap
/// ([`enforce_bandwidth_caps`]). All `/proc`,`/sys`,fs I/O happens with the platform lock
/// released (the log_shipper_loop idiom).
pub(crate) async fn metering_loop(
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    shipper: Arc<LogShipper>,
    db_registry: Option<Arc<DbRelayRegistry>>,
    // The L4 plane's drop/event counters are drained + logged here (observability §8), and its
    // reflection kill-switch is enforced: a flow flagged reflection-suspected (sustained
    // egress:ingress above `amp_k`, or a destination-entropy spike) force-hibernates its VM.
    l4_plane: Option<Arc<L4Plane>>,
    sent: SentByProxy,
    // Cut when the bandwidth cap puts a mail VM to sleep.
    mail_sessions: Arc<MailSessions>,
) {
    let mut state = metering::SamplerState::default();
    let mut unsaved = UnsavedUsage::default();
    let mut last_sample = Instant::now();
    let mut ticks: u64 = 0;

    loop {
        tokio::time::sleep(METERING_TICK).await;
        ticks += 1;

        // L4 observability + kill-switch (independent of the per-project rollups below). Drain the
        // per-reason drop/event counters and emit a sampled structured log so an operator can SEE a
        // spoof flood or reflection attempt in flight. Then force-hibernate any base project the
        // plane flagged reflection-suspected (design §8 automatic egress kill-switch): closing the
        // guest stops the reflected replies at the source, and the plane's own signature clears on
        // cooldown so it can wake again cleanly.
        if let Some(plane) = &l4_plane {
            let c = plane.drain_counters();
            if c.rate_cap
                | c.budget_full
                | c.warm_full_global
                | c.flow_full_project
                | c.flow_full_global
                | c.header_auth_fail
                | c.nonce_replay
                | c.stale_epoch
                | c.unknown_flow
                | c.egress_amp_clamp
                | c.egress_per_source
                | c.egress_per_victim
                | c.egress_per_project
                | c.egress_per_24
                | c.egress_global
                | c.c0_grant_rejected
                | c.wakes_admitted
                | c.promotions
                | c.reflection_shape_flagged
                != 0
            {
                info!(
                    target: "l4_metrics",
                    rate_cap = c.rate_cap, budget_full = c.budget_full, warm_full_global = c.warm_full_global,
                    flow_full_project = c.flow_full_project, flow_full_global = c.flow_full_global,
                    header_auth_fail = c.header_auth_fail, nonce_replay = c.nonce_replay, stale_epoch = c.stale_epoch,
                    // unknown_flow = an authenticated return frame for a flow_id the host no
                    // longer holds: the agent is pumping a tuple whose return leg is dead.
                    unknown_flow = c.unknown_flow,
                    egress_amp_clamp = c.egress_amp_clamp,
                    // egress_per_source = the TENANT's own per-(port,destination) cap refused it.
                    // egress_per_victim = the PLATFORM third-party backstop refused it. These are
                    // different questions and must never be read as one number: the second is the
                    // reflection bound, and a tick reporting only it used to emit no line at all.
                    egress_per_source = c.egress_per_source, egress_per_victim = c.egress_per_victim,
                    egress_per_project = c.egress_per_project, egress_per_24 = c.egress_per_24, egress_global = c.egress_global,
                    c0_grant_rejected = c.c0_grant_rejected, c0_grants = c.c0_grants,
                    wakes_admitted = c.wakes_admitted, wakes_coalesced = c.wakes_coalesced,
                    promotions = c.promotions, provisional_expired = c.provisional_expired,
                    reflection_shape_flagged = c.reflection_shape_flagged,
                    "l4 plane counters (tick)"
                );
            }
            // Not from `warm_projects()`: that is the billing view, which leaves the suspected out.
            for base in plane.reflection_suspected_projects() {
                let plane = plane.clone();
                let suspected = move |id: &str| plane.is_reflection_suspected(id);
                stop_suspected(base, suspected, &platform, &routing, &shipper).await;
            }
        }
        let now = jkbase_control::auth::timestamp();
        let hour_epoch = now / 3600 * 3600;
        // Snapshot everything we need under one platform lock, then release it
        // before any /proc, /sys, or filesystem I/O.
        let (running_pids, allocs, projects, data_dir, store, own_traffic) = {
            let plat = platform.lock().await;
            let running_pids: Vec<(String, u32)> = plat
                .vm_states
                .iter()
                .filter(|(_, s)| **s == VmLifecycle::Running)
                .filter_map(|(id, _)| {
                    plat.vms
                        .get(id)
                        .and_then(|vm| vm.pid())
                        .map(|pid| (id.clone(), pid))
                })
                .collect();
            // Without both lists nothing is read: a meter that is read is reset, and this usage
            // would have no row to go to. The next tick finds it still there.
            let lists = (plat.store.list_vm_allocations())
                .and_then(|allocs| Ok((allocs, plat.store.list_projects()?)));
            let (allocs, projects) = match lists {
                Ok(lists) => lists,
                Err(e) => {
                    tracing::warn!(error = %e, "metering: no list of projects; metered next time");
                    continue;
                }
            };
            let allocs: Vec<(String, String)> = allocs
                .into_iter()
                .map(|a| (a.project_id, a.tap_device))
                .collect();
            (
                running_pids,
                allocs,
                projects,
                plat.data_dir.clone(),
                plat.store.clone(),
                plat.own_traffic.clone(),
            )
        };

        let elapsed = last_sample.elapsed().as_secs().max(1);
        last_sample = Instant::now();

        // CPU deltas (only Running VMs have a live pid).
        let mut cpu: HashMap<String, u64> = HashMap::new();
        for (id, pid) in &running_pids {
            if let Some(cur) = metering::read_cpu_jiffies(*pid) {
                cpu.insert(id.clone(), state.cpu_delta(id, *pid, cur));
            }
        }
        // Bandwidth deltas from each VM's TAP, less what the host itself asked over it.
        let mut bw = state.tap_deltas(own_traffic.take(), &allocs, metering::read_tap_bytes);

        if let Some(edge) = &sent.static_edge {
            add_edge_bytes(&mut bw, edge.meter().drain());
            let st = edge.stats().drain();
            if !st.is_zero() {
                info!(
                    target: "static_edge",
                    sampled = st.sampled, matched = st.matched, mismatched = st.mismatched,
                    declined = st.declined.total(),
                    declined_server = st.declined.server,
                    declined_function = st.declined.function,
                    declined_no_tree = st.declined.no_tree,
                    declined_tables = st.declined.tables,
                    declined_unsure = st.declined.unsure,
                    declined_other = st.declined.other,
                    incomplete = st.incomplete, busy = st.busy,
                    served = st.served, limited = st.limited, too_slow = st.too_slow,
                    "static edge counters (tick)"
                );
            }
        }

        if let Some(files) = &sent.files_address {
            add_edge_bytes(&mut bw, files.meter().drain());
            let st = files.drain_stats();
            if st != Default::default() {
                info!(
                    target: "files_address",
                    served = st.served, limited = st.limited, failed = st.failed,
                    too_slow = st.too_slow, replaced = st.replaced,
                    "files address counters (tick)"
                );
            }
        }

        // Not into `bw`: see `SentByProxy`.
        let storage_downloads = sent.storage_downloads.drain();

        // A VM beside the app's (a dedicated DB VM, `{id}.db`) has its OWN alloc row but no project
        // row, so the per-project roll below skips it — accrue its usage under the rendered id (decision #3:
        // separate rows, added up by `Store::project_month_to_date`). cpu/bw are already keyed by
        // the rendered id. Storage is NOT: its `{id}.db.img` disk + `{id}.db.ext4` image are billed
        // on the BASE row by `project_storage_bytes`, the same figure the deploy + object-store
        // caps enforce — sampling them here too would double-bill.
        let sibling_vm_ids: Vec<String> = allocs
            .iter()
            .map(|(id, _)| id.clone())
            .filter(|id| vm_identity::split_vm_id(id).1.has_own_usage_row())
            .collect();

        // Whose usage this is. A delete meanwhile takes the bill with it: `UnsavedUsage::save` compares.
        let generations: HashMap<&str, &Option<String>> = projects
            .iter()
            .map(|p| (p.id.as_str(), &p.generation))
            .collect();

        // Sizing the disks and the commit wait for the disk: off the runtime, all of it.
        off_the_runtime(|| {
            let held_warm = rows_held_warm(db_registry.as_deref(), &running_pids, &data_dir);
            let sample = |id: &String, storage_bytes: u64| {
                let base = vm_identity::base_project_id(id);
                let (rx_bytes, tx_bytes) = bw.get(id).copied().unwrap_or((0, 0));
                UsageSample {
                    row: id.clone(),
                    generation: generations.get(base).copied().cloned().flatten(),
                    cpu_jiffies: cpu.get(id).copied().unwrap_or(0),
                    rx_bytes,
                    tx_bytes,
                    storage_bytes,
                    warm_seconds: if held_warm.contains(id) { elapsed } else { 0 },
                    storage_download_bytes: storage_downloads.get(id).copied().unwrap_or(0),
                }
            };
            let of_projects = projects.iter().map(|p| {
                let stored = jkbase_common::storage::project_storage_bytes(&data_dir, &p.id);
                sample(&p.id, stored)
            });
            let of_siblings = sibling_vm_ids.iter().map(|id| sample(id, 0));
            let samples = of_projects.chain(of_siblings);
            unsaved.push(UsageRound {
                hour_epoch,
                elapsed_secs: elapsed,
                // Nothing to record: no empty rows.
                samples: samples.filter(|s| !s.is_zero()).collect(),
            });
            match unsaved.save(&store) {
                Ok(unreadable) => {
                    for (row, e) in unreadable {
                        tracing::warn!(project = %row, error = %e, "metering: usage not added");
                    }
                }
                Err(e) => tracing::error!(
                    rounds = unsaved.rounds(), error = %e,
                    "metering: usage not written; it goes with the next round"
                ),
            }
        });

        let project_ids: Vec<String> = projects.into_iter().map(|p| p.id).collect();
        enforce_bandwidth_caps(
            &platform,
            &routing,
            &shipper,
            Clients {
                db_relays: db_registry.as_ref(),
                mail: &mail_sessions,
                static_edge: sent.static_edge.as_ref(),
                files_address: sent.files_address.as_ref(),
            },
            &store,
            &project_ids,
            now,
        )
        .await;

        // Prune old buckets roughly hourly (60 ticks * 60s).
        if ticks.is_multiple_of(60) {
            let cutoff_hour = now.saturating_sub(USAGE_RETENTION_SECS) / 3600 * 3600;
            if let Ok(n) = store.prune_usage(cutoff_hour)
                && n > 0
            {
                tracing::info!(pruned = n, "metering: pruned old usage buckets");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm_test_host::{Host, SOON, until};

    /// A tenant that restarts in a loop has the VM's lock at every tick.
    #[tokio::test]
    async fn a_suspected_vm_that_is_busy_stops_once_it_is_free() {
        const A: &str = "vmops-a";
        for suspected in [true, false] {
            let h = Host::new();
            let _reaper = h.run_vm(A).await.dies_when_killed();
            let busy = h.plat().await.vm_locks.try_lock(A).unwrap();
            let p = &h.planes;
            let still = move |_: &str| suspected;
            let tick = stop_suspected(A.into(), still, &p.platform, &p.routing, &p.shipper);
            tokio::time::timeout(SOON, tick).await.expect("no waiting");
            assert_eq!(h.state(A).await, Some(VmLifecycle::Running));
            until("the kill switch queues", async || busy.waited_for()).await;
            // The next restart comes after it.
            let platform = p.platform.clone();
            let next = async move { lock_vm(&platform, A, METERING_TICK).await };
            let next = tokio::spawn(next);
            drop(busy);
            let _next = next.await.unwrap().unwrap();
            let left = if suspected {
                VmLifecycle::Hibernated
            } else {
                VmLifecycle::Running
            };
            assert_eq!(h.state(A).await, Some(left));
        }
    }

    #[test]
    fn edge_bytes_join_the_tap_deltas() {
        let mut bw = HashMap::from([("a".to_string(), (1, 2))]);
        add_edge_bytes(
            &mut bw,
            HashMap::from([("a".to_string(), (10, 20)), ("b".to_string(), (0, 5))]),
        );
        assert_eq!(bw["a"], (11, 22));
        assert_eq!(
            bw["b"],
            (0, 5),
            "a project with no TAP delta still gets its edge bytes"
        );
    }
}

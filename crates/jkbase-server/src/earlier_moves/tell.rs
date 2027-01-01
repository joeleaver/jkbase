//! What is left of earlier releases, for the log and for the operator.

use super::{Mover, NotMoved, facts, policy};
use crate::metering::HZ;
use crate::platform::PlatformState;
use crate::vm_identity::{VmRole, split_vm_id};
use crate::wake::is_of_earlier_kind;
use jkbase_common::earlier_vms::{EarlierDeferred, EarlierSnapshot, EarlierVm, EarlierVms};
use jkbase_control::store::Store;
use std::time::Duration;
use tracing::{info, warn};

/// Whoever used a VM this lately counts as still using it.
const LATELY: Duration = Duration::from_secs(5 * 60);

fn role(id: &str) -> String {
    match split_vm_id(id).1 {
        VmRole::App => "app",
        VmRole::Db => "database",
        VmRole::Mail => "mail",
    }
    .into()
}

/// A time in ticks since the host's start, as unix seconds.
fn unix_of(ticks: u64) -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let start = stat.lines().find_map(|l| l.strip_prefix("btime "))?;
    Some(start.trim().parse::<u64>().ok()? + ticks / HZ)
}

/// All but the VMs.
fn in_store(store: &Store) -> anyhow::Result<EarlierVms> {
    let mut all = EarlierVms::default();
    for id in store.list_snapshot_ids()? {
        let Ok(snapshot) = store.get_snapshot_meta(&id) else {
            all.unreadable_snapshots += 1;
            continue;
        };
        // Else woken meanwhile.
        let Some(snapshot) = snapshot else { continue };
        if snapshot.unconfirmed {
            all.unconfirmed_snapshots.push(id.clone());
        }
        if is_of_earlier_kind(&snapshot) {
            all.snapshots.push(EarlierSnapshot {
                project: split_vm_id(&id).0.into(),
                role: role(&id),
                taken_unix: snapshot.created_at,
                vm: id,
            });
        }
    }
    for project in store.earlier_deferred_projects()? {
        let until_unix = match store.earlier_deferral(&project) {
            Ok(Some(d)) => Some(d.until_unix),
            Ok(None) => continue,
            Err(_) => None,
        };
        all.deferrals.push(EarlierDeferred {
            project,
            until_unix,
        });
    }
    Ok(all)
}

impl Mover {
    fn vms(&self, plat: &PlatformState) -> Vec<EarlierVm> {
        let tracker = self.activity.try_read().ok();
        let used = |id: &str| tracker.as_ref()?.get(id).copied();
        let earlier = plat.vms.iter();
        let earlier = earlier.filter(|(_, vm)| plat.sleeps.is_of_earlier_kind(vm));
        let mut vms: Vec<_> = earlier
            .map(|(id, vm)| {
                let facts = facts(plat, id);
                EarlierVm {
                    vm: id.clone(),
                    project: split_vm_id(id).0.into(),
                    role: role(id),
                    running_since_unix: vm.process().and_then(|p| unix_of(p.starttime)),
                    busy: (self.held)(id) || used(id).is_some_and(|at| at.elapsed() < LATELY),
                    flush_tries: (plat.flush_tries).count(id, plat.vm_incarnations.current(id)),
                    end_unix: facts.end(),
                    let_be: facts.may_move().err().map(|why| why.to_string()),
                }
            })
            .collect();
        vms.sort_by(|a, b| a.vm.cmp(&b.vm));
        vms
    }

    async fn all(&self) -> anyhow::Result<EarlierVms> {
        let (vms, since_unix, switch_on, store) = {
            let plat = self.planes.platform.lock().await;
            let vms = self.vms(&plat);
            (
                vms,
                plat.earlier_since,
                plat.earlier_launch,
                plat.store.clone(),
            )
        };
        Ok(EarlierVms {
            since_unix,
            end_unix: since_unix.map(|s| s.saturating_add(policy::REPLACED_WITHIN)),
            switch_on,
            vms,
            ..in_store(&store)?
        })
    }

    /// At each start and once a day. Once the first two are 0 on every host, this module can go.
    pub(super) async fn tell(&self) {
        let all = match self.all().await {
            Ok(all) => all,
            Err(e) => {
                warn!(error = %format!("{e:#}"), "what earlier releases left can't be counted");
                return;
            }
        };
        info!(
            vms = all.vms.len(),
            snapshots = all.snapshots.len(),
            unconfirmed_snapshots = all.unconfirmed_snapshots.len(),
            unreadable_snapshots = all.unreadable_snapshots,
            deferred_projects = all.deferrals.len(),
            switch_on = all.switch_on,
            "VMs and snapshots that earlier releases left"
        );
        let now = jkbase_control::auth::timestamp();
        if all.end_unix.is_some_and(|end| now >= end) && !all.vms.is_empty() {
            let left: Vec<_> = all.vms.iter().map(|v| v.vm.as_str()).collect();
            warn!(vms = ?left, "VMs of earlier releases still run after the time for replacing them");
        }
    }
}

#[async_trait::async_trait]
impl jkbase_control::api::EarlierVmsOnHost for Mover {
    async fn list(&self) -> anyhow::Result<EarlierVms> {
        self.all().await
    }

    async fn move_now(&self, vm: &str) -> Result<(), NotMoved> {
        self.replace(vm, super::By::Operator).await
    }
}

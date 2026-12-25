//! Mail VMs that outlived the last server: re-adopted only when allowed to run, provably ours, and
//! behind their fence; otherwise reaped. They are found by their jails, since a jailed Firecracker's
//! command line names no host path.

use super::end::{Then, end};
use super::{cut_off, may_run};
use crate::adoption::{AdoptOutcome, finish_adoption, proc_alive_at};
use crate::agent_client::{agent_alive, agent_protocol_version};
use crate::handoff::{self, HandoffRecord};
use crate::platform::PlatformState;
use crate::tap::assert_mail_fence;
use crate::vm_identity::{VmRole, split_vm_id, vm_id};
use crate::vm_launch::Launcher;
use anyhow::{Context, Result, ensure};
use jkbase_common::vm_paths;
use jkbase_control::store::Store;
use jkbase_proxy::DomainMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tracing::{error, info, warn};

/// What a server's start gives those it reaps, together. Only one that hangs takes longer, and is
/// seen to beside everything else.
const REAP_PATIENCE: Duration = Duration::from_secs(5);

/// At a server's start, before anything can wake a VM or free a slot.
pub(crate) async fn adopt_or_reap(
    platform: &Arc<Mutex<PlatformState>>,
    routing: &jkbase_proxy::RoutingTable,
    domain_map: &DomainMap,
) {
    let launcher = Launcher::of(&*platform.lock().await);
    let projects = match launcher.mail_jails() {
        Ok(p) => p,
        // Each wake reaps before it boots, and an orphan's slot isn't freed before a reap.
        // Till then one that survived must reach nothing: no record says it may run.
        Err(e) => {
            error!(error = %e, "mail jails can't be listed; none is re-adopted, all are cut off");
            let store = platform.lock().await.store.clone();
            return cut_off_all(&store).await;
        }
    };
    let mut reaped = JoinSet::new();
    for project in projects {
        let id = vm_id(&project, VmRole::Mail);
        let Some(vm) = platform.lock().await.vm_locks.try_lock(&id) else {
            error!(vm = %id, "mail VM busy at the server's start; left to whoever has it");
            continue;
        };
        let why = match examine(platform, &project, &id).await {
            Ok(rec) => {
                let (run, disk, lease, host) = {
                    let plat = platform.lock().await;
                    (
                        vm_paths::run(&plat.data_dir, &id),
                        plat.data_disk.clone(),
                        plat.lease.clone(),
                        plat.host_id.clone(),
                    )
                };
                let pid = rec.fc_pid;
                match finish_adoption(
                    platform, routing, domain_map, &run, &disk, &lease, &host, &id, pid, rec,
                )
                .await
                {
                    AdoptOutcome::Adopted | AdoptOutcome::SkippedPeerOwned => continue,
                    AdoptOutcome::Reaped => "it could not be taken over".to_string(),
                }
            }
            Err(e) => format!("{e:#}"),
        };
        warn!(vm = %id, why, "mail VM not re-adopted; reaping");
        let platform = platform.clone();
        reaped.spawn(async move {
            if let Err(e) = end(&platform, &vm, None, Then::Down).await {
                error!(vm = %id, error = %format!("{e:#}"), "mail VM not reaped");
            }
        });
    }
    let all = async { while reaped.join_next().await.is_some() {} };
    if tokio::time::timeout(REAP_PATIENCE, all).await.is_err() {
        warn!("a mail VM of the last server doesn't die; the start goes on");
        reaped.detach_all();
    }
}

/// Every mail VM with a slot on record.
pub(super) async fn cut_off_all(store: &Store) {
    let slots = match store.list_vm_allocations() {
        Ok(slots) => slots,
        Err(e) => return error!(error = %e, "nor can their slots; mail VMs may be running"),
    };
    for slot in slots {
        match split_vm_id(&slot.project_id).1 {
            VmRole::App | VmRole::Db => {}
            VmRole::Mail => cut_off(store, &slot.project_id).await,
        }
    }
}

/// Everything that must hold before a survivor counts as this project's running mail VM. That it
/// is in its jail, as its uid and under its limits, [`Launcher::adopt`] checks after this.
async fn examine(
    platform: &Mutex<PlatformState>,
    project: &str,
    id: &str,
) -> Result<HandoffRecord> {
    let (rec, slot) = {
        let plat = platform.lock().await;
        may_run(&plat.store, &plat.data_dir, project)?;
        let rec = handoff::read_strict(&vm_paths::run(&plat.data_dir, id), id)
            .context("no valid record of it")?;
        (rec, plat.store.get_vm_allocation(id)?)
    };
    let slot = slot.context("it has no slot")?;
    ensure!(
        (&slot.tap_device, &slot.ip) == (&rec.tap, &rec.ip),
        "its slot is another one now"
    );
    ensure!(
        proc_alive_at(rec.fc_pid, rec.fc_starttime),
        "its process is gone"
    );
    assert_mail_fence(&rec.tap).await.context("its fence")?;
    ensure!(agent_alive(&rec.ip).await, "its agent doesn't answer");
    ensure!(
        agent_protocol_version(&rec.ip).await == Some(jkbase_common::AGENT_PROTOCOL_VERSION),
        "its agent is of another version"
    );
    info!(vm = %id, "mail VM outlived the last server");
    Ok(rec)
}

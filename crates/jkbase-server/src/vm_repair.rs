//! What puts an app VM right that a boot left half-done: one that runs without a route, and the
//! remains of a cold boot that failed. Both run as the elected wake driver (`Waking` is set), so no
//! deploy, wake, hibernation or teardown works on the VM meanwhile.

use crate::agent_client::{agent_alive, sync_agent, wait_for_agent};
use crate::platform::{PlatformState, VmLifecycle};
use crate::teardown::force_stop_locked;
use crate::vm_routes::register_routes;
use crate::vm_runtime::reap_firecracker;
use anyhow::Result;
use jkbase_common::routing::{drop_vm_routes, vm_key};
use jkbase_proxy::{DomainMap, RoutingTable};
use tokio::sync::Mutex;
use tracing::{info, warn};

/// The VM `id` ran without a route. Route it if it is the project's committed VM and its agent
/// answers, and return its address. Otherwise stop it and return `None`, still `Waking`: the caller
/// boots it afresh.
pub(crate) async fn route_or_stop(
    id: &str,
    platform: &Mutex<PlatformState>,
    routing: &RoutingTable,
    domain_map: &DomainMap,
) -> Result<Option<String>> {
    let (marker, alloc) = {
        let plat = platform.lock().await;
        // Without its handle nothing says that whoever answers at the address is this VM.
        let marker = plat.vm_incarnations.current(id);
        let marker = marker.filter(|_| plat.vms.contains_key(id));
        (marker, plat.store.get_vm_allocation(id)?)
    };
    if let (Some(marker), Some(alloc)) = (marker, &alloc) {
        // A deploy that gave up on a slow agent leaves such a VM, so wait as long as it did.
        if wait_for_agent(&alloc.ip).await.is_ok() && agent_alive(&alloc.ip).await {
            let mut plat = platform.lock().await;
            anyhow::ensure!(
                plat.vm_incarnations.is_current(id, marker),
                "the VM of {id} was stopped before it was routed"
            );
            register_routes(&plat, routing, domain_map, id, &alloc.ip).await?;
            plat.vm_states.insert(id.to_string(), VmLifecycle::Running);
            info!(project = %id, ip = %alloc.ip, "VM ran without a route; routed");
            return Ok(Some(alloc.ip.clone()));
        }
        sync_agent(&alloc.ip).await;
    }
    warn!(project = %id, "VM runs without a route and doesn't answer; restarting it");
    let mut plat = platform.lock().await;
    force_stop_locked(&mut plat, id).await;
    plat.vm_states.insert(id.to_string(), VmLifecycle::Waking);
    Ok(None)
}

/// A cold boot of `id`, which had no allocation, failed: stop what it left and give up the slot it
/// took, so that the next one starts over, in the same slot if it comes soon
/// (`Store::allocate_vm`). Kept with its allocation, the VM would next be booted from a metadata
/// image that may never have been built. A VM that is routed stays: its app is up, and what failed
/// came after it (the dedicated DB VM).
pub(crate) async fn undo_cold_boot(
    id: &str,
    platform: &Mutex<PlatformState>,
    routing: &RoutingTable,
) {
    let mut plat = platform.lock().await;
    if plat.vms.contains_key(id) && routing.read().await.contains_key(&vm_key(id)) {
        return;
    }
    drop_vm_routes(&mut *routing.write().await, id);
    force_stop_locked(&mut plat, id).await;
    // Still the caller's to end, once the failure is on record.
    plat.vm_states.insert(id.to_string(), VmLifecycle::Waking);
    // Once it has rested, the address may go to another project, so nothing may still speak from it.
    match reap_firecracker(id).await {
        Ok(()) => {
            if let Err(e) = plat.store.remove_vm_allocation(id) {
                warn!(project = %id, error = %e, "allocation of a failed cold boot not freed");
            }
        }
        Err(e) => warn!(project = %id, error = %e, "keeping the allocation of a failed cold boot"),
    }
}

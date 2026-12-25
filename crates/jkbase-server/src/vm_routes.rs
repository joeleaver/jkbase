//! Registering an app VM's fast-path routes. A route is a promise that everything arriving for a
//! host reaches the project that owns it, so it is only ever made for the VM committed right now,
//! checked in the same critical section that writes the tables.

use crate::platform::{PlatformState, VmLifecycle};
use anyhow::{Result, ensure};
use jkbase_proxy::{DomainMap, DomainTarget, RoutingTable};
use tokio::sync::Mutex;

/// Point all of project `id`'s Active hosts at its VM's `ip`. The caller holds the platform lock and
/// has checked under it that this VM is the project's current one.
///
/// The project and its domains are read with both tables locked: a delete or a released domain drops
/// its record BEFORE its route, so either the record is already gone here, or the route written here
/// is still ahead of its removal. A host that the map gives to another project is left alone.
pub(crate) async fn register_routes(
    plat: &PlatformState,
    routing: &RoutingTable,
    domain_map: &DomainMap,
    id: &str,
    ip: &str,
) -> Result<()> {
    let mut table = routing.write().await;
    let mut map = domain_map.write().await;
    ensure!(
        plat.store.get_project(id)?.is_some(),
        "project {id} is deleted; not routing its VM"
    );
    // The primary label always routes, even if its DomainRecord predates the registry.
    let primary = DomainTarget {
        project_id: id.to_string(),
        site: None,
        acme_delegation: None,
    };
    if map.entry(id.to_string()).or_insert(primary).project_id == id {
        table.insert(id.to_string(), ip.to_string());
    }
    for d in plat.store.list_active_domains_for_project(id)? {
        if map.get(&d.host).is_some_and(|t| t.project_id != id) {
            continue;
        }
        table.insert(d.host.clone(), ip.to_string());
        map.insert(d.host.clone(), d.target());
    }
    Ok(())
}

/// Route the VM committed as `marker`, if it is still the project's running one: whoever waited for
/// its agent did so without the platform lock.
pub(crate) async fn route_if_current(
    platform: &Mutex<PlatformState>,
    routing: &RoutingTable,
    domain_map: &DomainMap,
    id: &str,
    marker: u64,
    ip: &str,
) -> Result<()> {
    let plat = platform.lock().await;
    ensure!(
        plat.vm_incarnations.is_current(id, marker)
            && plat.vm_states.get(id) == Some(&VmLifecycle::Running),
        "the VM of {id} was replaced or stopped before it was routed"
    );
    register_routes(&plat, routing, domain_map, id, ip).await
}

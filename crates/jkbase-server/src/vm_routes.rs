//! Registering an app VM's fast-path routes. A route is a promise that everything arriving for a
//! host reaches the project that owns it, so it is only ever made for the VM committed right now,
//! checked in the same critical section that writes the tables.

use crate::platform::{PlatformState, VmLifecycle};
use anyhow::{Result, ensure};
use jkbase_common::routing::{drop_vm_routes, vm_key};
use jkbase_proxy::{DomainMap, DomainTarget, RoutingTable};
use std::collections::HashMap;
use tokio::sync::Mutex;

/// Point all of project `id`'s Active hosts at its VM's `ip`. The caller holds the platform lock and
/// has checked under it that this VM is the project's current one.
pub(crate) async fn register_routes(
    plat: &PlatformState,
    routing: &RoutingTable,
    domain_map: &DomainMap,
    id: &str,
    ip: &str,
) -> Result<()> {
    let mut table = routing.write().await;
    let mut map = domain_map.write().await;
    map.extend(route_hosts(plat, &mut table, id, ip)?);
    Ok(())
}

/// [`register_routes`] for the locked `table`. Returns the hosts, for the domain map.
///
/// The project and its domains are read with the table locked: a delete or a released domain drops
/// its record BEFORE its route, so either the record is already gone here, or the route written here
/// is still ahead of its removal. The registry alone says whose a host is, the id's own label
/// included, which another tenant may have claimed since.
pub(crate) fn route_hosts(
    plat: &PlatformState,
    table: &mut HashMap<String, String>,
    id: &str,
    ip: &str,
) -> Result<Vec<(String, DomainTarget)>> {
    ensure!(
        plat.store.get_project(id)?.is_some(),
        "project {id} is deleted; not routing its VM"
    );
    let mut hosts = vec![];
    // The primary label always routes, even if its DomainRecord predates the registry.
    if plat
        .store
        .get_domain(id)?
        .is_none_or(|d| d.project_id == id)
    {
        let primary = DomainTarget {
            project_id: id.to_string(),
            site: None,
            acme_delegation: None,
        };
        hosts.push((id.to_string(), primary));
    }
    let active = plat.store.list_active_domains_for_project(id)?;
    hosts.extend(active.into_iter().map(|d| (d.host.clone(), d.target())));
    // First whatever it had: a host may have moved on.
    drop_vm_routes(table, id);
    for host in hosts.iter().map(|(h, _)| h.clone()).chain([vm_key(id)]) {
        table.insert(host, ip.to_string());
    }
    Ok(hosts)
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

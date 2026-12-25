//! The proxy's two tables: host → VM address ([`RoutingTable`]) and host → project ([`DomainMap`]).
//!
//! A route is a promise that everything arriving for a host reaches the project that owns it. So all
//! that is written here is written under the platform lock, by the holder of the VM's lock, for the VM
//! committed right now, and only for the hosts that the domain registry gives its project. Beside them
//! the VM has a key of its own ([`vm_key`]), there while it is up and routed: by its address its routes
//! are found again, whatever became of the hosts' rows.
//!
//! The control API changes the tables too, for one host at a time, after it has changed the host's row.
//! So whoever writes here reads the rows with the routing table held: a row removed later is then also
//! taken out of the tables later. Order: the routing table, then the domain map.

use crate::boot::Planes;
use crate::platform::{PlatformState, VmLifecycle};
use crate::wake_commit::still_this_incarnation;
use anyhow::{Result, ensure};
use jkbase_common::routing::{drop_vm_routes, vm_key};
use jkbase_proxy::{DomainMap, DomainTarget, RoutingTable};
use std::collections::HashMap;

/// Where project `id`'s app VM is, if it is up and routed.
pub(crate) async fn route_of(routing: &RoutingTable, id: &str) -> Option<String> {
    routing.read().await.get(&vm_key(id)).cloned()
}

/// Point all of project `id`'s Active hosts at its VM, and make sure that they resolve to it. Refused
/// if the project isn't the incarnation `generation` any more, as the address will be somebody else's,
/// or if the VM isn't its running one: a self-fence doesn't wait for the VM's lock.
pub(crate) async fn register_routes(
    plat: &PlatformState,
    routing: &RoutingTable,
    domain_map: &DomainMap,
    id: &str,
    generation: Option<&str>,
    ip: &str,
) -> Result<()> {
    let mut table = routing.write().await;
    let mut map = domain_map.write().await;
    map.extend(route_hosts(plat, &mut table, id, generation, ip)?);
    Ok(())
}

/// [`register_routes`] for the locked `table`. Returns the hosts, for the domain map.
pub(crate) fn route_hosts(
    plat: &PlatformState,
    table: &mut HashMap<String, String>,
    id: &str,
    generation: Option<&str>,
    ip: &str,
) -> Result<Vec<(String, DomainTarget)>> {
    let store = &plat.store;
    ensure!(
        still_this_incarnation(store, id, generation),
        "project {id} was deleted or replaced meanwhile"
    );
    ensure!(
        plat.vm_incarnations.current(id).is_some()
            && plat.vms.contains_key(id)
            && plat.vm_states.get(id) == Some(&VmLifecycle::Running),
        "the VM of {id} was stopped before it was routed"
    );
    let mut hosts = vec![];
    // The primary label always routes, even if its DomainRecord predates the registry, but for one
    // that the project gave up and another has now.
    if store.get_domain(id)?.is_none_or(|d| d.project_id == id) {
        let primary = DomainTarget {
            project_id: id.to_string(),
            site: None,
            acme_delegation: None,
        };
        hosts.push((id.to_string(), primary));
    }
    let active = store.list_active_domains_for_project(id)?;
    hosts.extend(active.into_iter().map(|d| (d.host.clone(), d.target())));
    // First whatever it had: a host may have moved on.
    drop_vm_routes(table, id);
    for host in hosts.iter().map(|(h, _)| h.clone()).chain([vm_key(id)]) {
        table.insert(host, ip.to_string());
    }
    Ok(hosts)
}

/// Take the routes to project `id`'s VM away: its next request goes through a wake. The domain map
/// stays, so that its hosts still resolve.
pub(crate) async fn drop_routes(routing: &RoutingTable, id: &str) {
    drop_vm_routes(&mut *routing.write().await, id);
}

/// Take a deleted project out of both tables. By what they say, as its rows are gone by now. The caller
/// holds the VM's lock and hasn't freed its address yet, which the next VM gets.
pub(crate) async fn forget_project(planes: &Planes, id: &str) {
    let _plat = planes.platform.lock().await;
    let mut table = planes.routing.write().await;
    let mut map = planes.domains.write().await;
    drop_vm_routes(&mut table, id);
    map.retain(|host, target| {
        let gone = target.project_id == id;
        if gone {
            table.remove(host);
        }
        !gone
    });
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;

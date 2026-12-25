//! The proxy's two tables: host → VM address ([`RoutingTable`]) and host → project ([`DomainMap`]).
//! The control API changes them too, for one host at a time, after it has changed the host's row. So
//! whoever writes here holds both tables, the routing table first, and reads the rows under them: a row
//! removed later is then also taken out of the tables later.

use crate::boot::Planes;
use crate::platform::PlatformState;
use crate::wake_commit::still_this_incarnation;
use anyhow::Result;
use jkbase_control::store::{DomainStatus, Store};
use jkbase_proxy::{DomainMap, DomainTarget, RoutingTable};
use std::collections::HashMap;

/// Whether the key `id` is `id`'s own. A project that gave up its primary host doesn't have it any
/// more, and another one may.
pub(crate) fn owns_key(map: &HashMap<String, DomainTarget>, id: &str) -> bool {
    map.get(id).is_none_or(|t| t.project_id == id)
}

/// Where the key `id` leads, if it is `id`'s own.
pub(crate) async fn route_of(
    routing: &RoutingTable,
    domain_map: &DomainMap,
    id: &str,
) -> Option<String> {
    let table = routing.read().await;
    let own = owns_key(&*domain_map.read().await, id);
    table.get(id).filter(|_| own).cloned()
}

/// Point all of project `id`'s Active hosts at its VM, and make sure that they resolve to it. Refused if
/// the project isn't the incarnation `generation` any more: the address will be somebody else's.
pub(crate) async fn register_active_routes(
    store: &Store,
    routing: &RoutingTable,
    domain_map: &DomainMap,
    id: &str,
    generation: Option<&str>,
    ip: &str,
) -> Result<()> {
    // Listed before the tables are held, as that reads every row. A host that is added meanwhile gets
    // its route at its first request, one that is removed is noticed below.
    let listed = store
        .list_active_domains_for_project(id)
        .unwrap_or_default();
    let mut table = routing.write().await;
    let mut map = domain_map.write().await;
    anyhow::ensure!(
        still_this_incarnation(store, id, generation),
        "project {id} was deleted or replaced meanwhile"
    );
    // The primary label always routes, even if its DomainRecord predates the registry.
    if owns_key(&map, id) {
        table.insert(id.to_string(), ip.to_string());
        map.entry(id.to_string()).or_insert_with(|| DomainTarget {
            project_id: id.to_string(),
            site: None,
            acme_delegation: None,
        });
    }
    for host in listed.iter().map(|d| &d.host) {
        if let Ok(Some(d)) = store.get_domain(host)
            && d.project_id == id
            && d.status == DomainStatus::Active
        {
            table.insert(host.clone(), ip.to_string());
            map.insert(host.clone(), d.target());
        }
    }
    Ok(())
}

/// The address of `id`'s VM, by which its routes are found whatever became of their rows.
fn address_of(store: &Store, id: &str) -> Option<String> {
    Some(store.get_vm_allocation(id).ok()??.ip)
}

/// Take a project's fast-path routes away: its next request goes through a wake. The domain map stays,
/// so that its hosts still resolve. By the address, as the key `id` may be another project's
/// ([`owns_key`]). Returns their hosts, for [`restore_routes`].
pub(crate) async fn drop_routes(
    plat: &PlatformState,
    routing: &RoutingTable,
    id: &str,
) -> Vec<String> {
    let ip = address_of(&plat.store, id);
    let mut table = routing.write().await;
    let ours = |host: &str, to: &str| ip.as_ref().map_or(host == id, |ip| to == ip);
    let gone = table.iter().filter(|(host, to)| ours(host, to));
    let gone = gone.map(|(host, _)| host.clone()).collect();
    table.retain(|host, to| !ours(host, to));
    gone
}

/// Put back what [`drop_routes`] took of a VM that is up again after all, but for the hosts the project
/// lost since. One it got since has its route at its first request. The domain map never changed.
pub(crate) async fn restore_routes(
    store: &Store,
    routing: &RoutingTable,
    id: &str,
    hosts: &[String],
    ip: &str,
) {
    // The rows are read under the table, as for every writer here.
    let mut table = routing.write().await;
    for host in hosts {
        let ours = match store.get_domain(host) {
            Ok(Some(d)) => d.project_id == id && d.status == DomainStatus::Active,
            // The primary label may predate the registry.
            Ok(None) => host == id,
            Err(_) => false,
        };
        if ours {
            table.insert(host.clone(), ip.to_string());
        }
    }
}

/// Take a deleted project out of both tables. By what they say, as its rows are gone by now. The caller
/// holds the VM's lock and hasn't freed its address yet, which the next VM gets.
pub(crate) async fn forget_project(planes: &Planes, id: &str) {
    let store = planes.platform.lock().await.store.clone();
    let ip = address_of(&store, id);
    let mut table = planes.routing.write().await;
    let mut map = planes.domains.write().await;
    if owns_key(&map, id) {
        table.remove(id);
    }
    map.retain(|host, target| {
        let gone = target.project_id == id;
        if gone {
            table.remove(host);
        }
        !gone
    });
    table.retain(|_, to| Some(&*to) != ip.as_ref());
}

#[cfg(test)]
#[path = "routes_tests.rs"]
mod tests;

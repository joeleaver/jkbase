//! Keeping the routing map and certificates in step with the domain table, including
//! the deploy-time domain reconciliation.

use super::*;
use jkbase_common::routing::vm_key;

/// Insert an Active domain into the in-memory maps. Adds to `routes` only when
/// the owning project is already running (its VM's key is present), so we
/// never point traffic at a hibernated VM's stale IP, nor leave the host with a
/// VM of whoever had it before.
pub(super) async fn activate_domain(state: &AppState, record: &DomainRecord) {
    if let Some(ref dm) = state.domain_map {
        dm.write()
            .await
            .insert(record.host.clone(), record.target());
    }
    if let Some(ref rt) = state.routing_table {
        let mut table = rt.write().await;
        match table.get(&vm_key(&record.project_id)).cloned() {
            Some(ip) => table.insert(record.host.clone(), ip),
            None => table.remove(&record.host),
        };
    }
}

/// Drop a released host from routing AND its cert, so a removed domain (notably a
/// wildcard, whose cert covers every label under its base) is neither served nor renewed.
pub(super) async fn deactivate_host(state: &AppState, host: &str) {
    if let Some(ref dm) = state.domain_map {
        dm.write().await.remove(host);
    }
    if let Some(ref rt) = state.routing_table {
        rt.write().await.remove(host);
    }
    // Bare labels are platform subdomains (covered by the platform wildcard) — no cert.
    if host.contains('.')
        && let Some(ref remove) = state.cert_remove
    {
        remove(host.to_string());
    }
}

/// Keep `project.domains` as a denormalized cache (used by ProjectResponse) of
/// the project's VERIFIED exact hosts. Best-effort.
///
/// Pending and wildcard hosts are deliberately left out: a pre-wildcard binary's boot
/// grandfathering recreates every cached host that has no DOMAINS row as an ACTIVE
/// custom domain with no proof — and wildcard rows live in a table it never reads, so
/// any cached `*.x` (or a pending host whose row was since dropped) would come back
/// "verified" after a rollback.
pub(super) fn refresh_domain_cache(state: &AppState, project_id: &str) -> anyhow::Result<()> {
    if let Some(mut project) = state.store.get_project(project_id)? {
        let mut hosts: Vec<String> = state
            .store
            .list_domains_for_project(project_id)?
            .into_iter()
            .filter(|d| d.host != project_id) // exclude the primary label
            .filter(|d| d.status == DomainStatus::Active && d.kind != DomainKind::Wildcard)
            .map(|d| d.host)
            .collect();
        hosts.sort();
        if project.domains != hosts {
            project.domains = hosts;
            state.store.update_project(&project)?;
        }
    }
    Ok(())
}

pub(super) async fn reconcile_deploy_domains(
    state: &AppState,
    project: &Project,
    deploy_path: &std::path::Path,
) {
    let Some(tenant_id) = project.tenant_id.clone() else {
        return;
    };

    // (raw host, optional site name)
    let mut declared: Vec<(String, Option<String>)> = Vec::new();

    let sites: Vec<jkbase_common::config::ResolvedSite> =
        std::fs::read_to_string(deploy_path.join("_sites.json"))
            .ok()
            .and_then(|c| serde_json::from_str(&c).ok())
            .unwrap_or_default();
    for s in sites {
        if let Some(domain) = s.domain {
            declared.push((domain, Some(s.name)));
        }
    }
    let legacy: Vec<String> = std::fs::read_to_string(deploy_path.join("_domains.json"))
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default();
    for d in legacy {
        declared.push((d, None));
    }

    for (raw, site) in declared {
        let (host, kind) = match derive_host_key(&raw, &state.platform_domain) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(project = %project.id, domain = %raw, error = %e, "skipping invalid declared domain");
                continue;
            }
        };
        match state.store.get_domain(&host) {
            Ok(Some(existing)) if existing.project_id == project.id => continue, // already ours
            Ok(Some(_)) => {
                tracing::warn!(project = %project.id, host = %host, "declared domain owned by another project, skipping");
                continue;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(project = %project.id, host = %host, error = %e, "domain lookup failed");
                continue;
            }
        }
        if crate::store::host_is_reserved(&host) {
            tracing::warn!(project = %project.id, host = %host, "declared domain is reserved, skipping");
            continue;
        }
        if kind == DomainKind::Wildcard && state.wildcard_support == WildcardSupport::Unsupported {
            tracing::warn!(project = %project.id, host = %host, "declared wildcard needs an ACME DNS-01 backend, skipping");
            continue;
        }
        if foreign_active_owner(state, &tenant_id, &ownership_conflicts(&host, kind)).is_some() {
            tracing::warn!(project = %project.id, host = %host, "declared domain overlaps another account's verified name, skipping");
            continue;
        }
        let record = match new_domain_record(state, &host, kind, &project.id, &tenant_id, site) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(project = %project.id, host = %host, error = %e, "failed to build domain record");
                continue;
            }
        };
        let status = record.status;
        // Wildcards go through the capped claim; a refusal is just "not claimed".
        let claimed = if kind == DomainKind::Wildcard {
            Ok(claim_wildcard(state, &record).is_none())
        } else {
            state
                .store
                .claim_project_domain(&record)
                .map(|c| c == crate::store::ProjectDomainClaim::Claimed)
        };
        match claimed {
            Ok(true) => {
                if record.status == DomainStatus::Active {
                    activate_domain(state, &record).await;
                }
                info!(project = %project.id, host = %host, ?status, "declared domain reconciled");
            }
            Ok(false) => {} // lost a race; leave it
            Err(e) => {
                tracing::warn!(project = %project.id, host = %host, error = %e, "failed to claim declared domain");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ProjectState;

    /// A host claimed anew leads to its project's VM, or to none while that sleeps: never on to the
    /// VM of whoever had it, nor to the one that a host named like the project leads to.
    #[tokio::test]
    async fn a_claimed_host_leads_to_its_projects_vm_or_none() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        let logs = LogStore::new(dir.path().join("logs"));
        let mut state = AppState::new(store, logs, dir.path().into());
        let routes = RoutingTable::default();
        state.routing_table = Some(routes.clone());
        let claimed = DomainRecord {
            host: "shop".into(),
            project_id: "b".into(),
            tenant_id: "t".into(),
            site: None,
            kind: DomainKind::Subdomain,
            status: DomainStatus::Active,
            token: String::new(),
            created_at: 0,
            acme_delegation: None,
        };
        for (host, ip) in [("shop", "ip-a"), ("b", "ip-a")] {
            routes.write().await.insert(host.into(), ip.into());
        }
        activate_domain(&state, &claimed).await;
        assert_eq!(routes.read().await.get("shop"), None);
        routes.write().await.insert(vm_key("b"), "ip-b".into());
        activate_domain(&state, &claimed).await;
        assert_eq!(routes.read().await["shop"], "ip-b");
    }

    /// A route left behind would lead a recreated project to whoever has the address by then.
    #[tokio::test]
    async fn a_deleted_projects_vm_has_no_route_left() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        let project = Project {
            id: "app".into(),
            name: "app".into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        };
        store.create_project(&project).unwrap();
        store.tombstone_project("app").unwrap().unwrap();
        let logs = LogStore::new(dir.path().join("logs"));
        let mut state = AppState::new(store, logs, dir.path().join("hosting"));
        let routes = RoutingTable::default();
        state.routing_table = Some(routes.clone());
        for (key, ip) in [(vm_key("app"), "ip-a"), (vm_key("b"), "ip-b")] {
            routes.write().await.insert(key, ip.into());
        }
        project_delete::finish_project_delete(&state, "app").await;
        let routes = routes.read().await;
        assert_eq!(routes.keys().collect::<Vec<_>>(), [&vm_key("b")]);
    }
}

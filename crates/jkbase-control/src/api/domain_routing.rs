//! Keeping the routing map and certificates in step with the domain table, including
//! the deploy-time domain reconciliation.

use super::*;
use jkbase_common::routing::vm_key;

/// Bring `host`'s entries in the in-memory maps in line with its row, which the caller has just changed.
/// The row is read with both maps held (the routing table first, as everywhere), not taken from the
/// caller: it may be gone or another project's since. Whether the host is Active.
///
/// It gets a route only while its project runs (its VM's key is present), so we never point traffic at
/// a hibernated VM's stale IP, nor leave the host with a VM of whoever had it before.
async fn sync_host(state: &AppState, host: &str) -> bool {
    let mut routes = match &state.routing_table {
        Some(rt) => Some(rt.write().await),
        None => None,
    };
    let mut map = match &state.domain_map {
        Some(dm) => Some(dm.write().await),
        None => None,
    };
    let row = state.store.get_domain(host).unwrap_or_else(|e| {
        tracing::error!(host, error = %e, "domain row unreadable; the host isn't served");
        None
    });
    let active = row.filter(|r| r.status == DomainStatus::Active);
    let owner = active.as_ref().map(|r| vm_key(&r.project_id));
    let ip = match (&routes, owner) {
        (Some(table), Some(key)) => table.get(&key).cloned(),
        _ => None,
    };
    if let Some(map) = &mut map {
        match &active {
            Some(r) => map.insert(host.to_string(), r.target()),
            None => map.remove(host),
        };
    }
    if let Some(table) = &mut routes {
        match ip {
            Some(ip) => table.insert(host.to_string(), ip),
            None => table.remove(host),
        };
    }
    active.is_some()
}

/// Serve a host whose row was just made Active.
pub(super) async fn activate_domain(state: &AppState, record: &DomainRecord) {
    sync_host(state, &record.host).await;
    // A verified website has its name before a mail server does.
    state.mail_names.remove(&record.host);
}

/// Drop a released host from routing AND its cert, so a removed domain (notably a
/// wildcard, whose cert covers every label under its base) is neither served nor renewed.
pub(super) async fn deactivate_host(state: &AppState, host: &str) {
    let taken_over = sync_host(state, host).await;
    // Bare labels are platform subdomains (covered by the platform wildcard) — no cert.
    // Nor is one dropped that a mail server name has: anybody can claim that host, unproven, and
    // let it go again.
    if !taken_over
        && host.contains('.')
        && !state.mail_names.has(host)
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
    if let Some(project) = state.store.get_project(project_id)? {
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
            state.store.set_project_domains(&project, hosts)?;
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

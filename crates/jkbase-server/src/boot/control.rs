//! The control app's state: TLS hooks, wildcard support and the lifecycle callbacks that
//! hand deploys, prechecks, teardowns and DB drops to this server.

use super::Planes;
use super::tls::Tls;
use crate::cli::Args;
use crate::deploy_gate::deploy_refusal;
use crate::vm_ops;
use jkbase_control::api::{AppState, DeployCommit};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::Store;
use jkbase_proxy::DomainMap;
use std::path::PathBuf;
use std::sync::Arc;

/// The control app's state over a clone of `store` (the caller keeps its own handle for the
/// managed-DB reach-plane auth callback and the data planes).
pub(crate) fn app_state(
    args: &Args,
    store: &Store,
    log_store: &LogStore,
    deploy_dir: PathBuf,
    routing_table: &jkbase_proxy::RoutingTable,
    domain_map: &DomainMap,
    tls: &Tls,
) -> anyhow::Result<AppState> {
    let Tls {
        acme_delegation_zone,
        acme_budget,
        cert_manager,
    } = tls;
    let mut state = AppState::new(store.clone(), log_store.clone(), deploy_dir);
    state.mailboxes = crate::mail_vm::switched_on(store, args.mail_vm_budget_mib)?;
    state.mail_edge_addr = super::mail::edge_http_addr(args)?;
    state.mail_vm_budget_mib = args.mail_vm_budget_mib;
    state.mail_source_page = crate::layer_plan::source_page(
        args.mail_source_on_request.as_deref(),
        args.mail_source_url.as_deref(),
    );
    state.needs_file = Some(args.data_dir.join(jkbase_control::store::NEEDS_FILE));
    state.routing_table = Some(routing_table.clone());
    state.domain_map = Some(domain_map.clone());
    state.platform_domain = args.domain.clone();
    state.admin_token = args.admin_token.as_ref().map(|t| t.expose().to_string());
    if let Some(cm) = cert_manager {
        // An explicit request (verify / re-verify) re-arms a backed-off or abandoned
        // wildcard; the reconcile loop honours the backoff.
        let cm_req = cm.clone();
        state.mail_names = cm.mail_names();
        state.cert_request = Some(Arc::new(move |host: String| cm_req.request_cert(host)));
        let cm_status = cm.clone();
        state.cert_status = Some(Arc::new(move |host: &str| {
            use jkbase_control::api::CertState;
            use jkbase_proxy::tls::HostCertState;
            // One that has expired is loaded still, and no use to anybody.
            let live = cm_status.host_cert_live(host);
            match cm_status.cert_state(host) {
                HostCertState::Issued if !live => CertState::Missing,
                HostCertState::RenewalFailed { retry_at } if !live => CertState::Failed { retry_at },
                HostCertState::Missing => CertState::Missing,
                HostCertState::Issued => CertState::Issued,
                HostCertState::Failed { retry_at } => CertState::Failed { retry_at },
                HostCertState::RenewalFailed { retry_at } => CertState::RenewalFailed { retry_at },
            }
        }));
        let cm_remove = cm.clone();
        state.cert_remove = Some(Arc::new(move |host: String| cm_remove.forget_cert(&host)));
    }
    state.wildcard_limits.max_per_tenant = args.max_wildcard_domains_per_tenant;
    state.acme_budget = acme_budget.clone();
    // Every TLS config carries a DNS-01 backend (it's how the platform wildcard issues),
    // so wildcards are always issuable with TLS on; without TLS they route on plain HTTP.
    state.wildcard_support = if cert_manager.is_some() {
        jkbase_control::api::WildcardSupport::Dns01 {
            zone: acme_delegation_zone.clone(),
        }
    } else {
        jkbase_control::api::WildcardSupport::PlainHttp
    };
    Ok(state)
}

pub(crate) fn wire_lifecycle_callbacks(state: &mut AppState, planes: &Planes) {
    let planes_for_cb = planes.clone();
    state.deploy_callback = Some(Box::new(
        move |project_id: String, _version: u64, commit: DeployCommit| {
            Box::pin(vm_ops::deploy(planes_for_cb.clone(), project_id, commit))
        },
    ));

    let platform_for_precheck = planes.platform.clone();
    state.deploy_precheck_callback = Some(Box::new(
        move |project_id: String, deployment_dir: PathBuf| {
            let platform = platform_for_precheck.clone();
            Box::pin(async move {
                let plat = platform.lock().await;
                deploy_refusal(&plat, &project_id, &deployment_dir).await
            })
        },
    ));

    let planes_for_teardown = planes.clone();
    state.teardown_callback = Some(Box::new(move |project_id: String| {
        Box::pin(vm_ops::teardown(planes_for_teardown.clone(), project_id))
    }));

    let platform_for_db_drop = planes.platform.clone();
    state.db_drop_callback = Some(Box::new(move |project_id: String| {
        let platform = platform_for_db_drop.clone();
        Box::pin(vm_ops::drop_dedicated_db(platform, project_id))
    }));
}

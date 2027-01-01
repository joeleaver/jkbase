//! The control-plane HTTP API: [`router`] wires every endpoint; handlers live in one
//! submodule per responsibility, sharing [`AppState`] and the error helpers.

use crate::auth::{self, Tenant};
use crate::domain_name::derive_host_key;
use crate::logstore::LogStore;
use crate::store::{
    BuildPhase, BuildRecord, DomainKind, DomainRecord, DomainStatus, PortAllocation, Project, Store,
};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use http_body_util::BodyExt;
use jkbase_common::routing::DomainTarget;
pub use jkbase_common::served_deployment::{ServedDeployment, ServedDeployments};
pub use jkbase_common::static_edge_switch::StaticEdgeSwitch;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path as FsPath, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tracing::info;

mod db;
use db::{
    db_query, db_rewrite_covers, db_schema, db_schema_apply, db_status, drop_dedicated_db,
    list_db_backups, trigger_db_backup,
};
mod db_restore;
use db_restore::{last_db_restore, restore_db_backup};

mod access_keys;
mod accounts;
mod activation;
mod api_tokens;
mod auth_keys;
mod backup;
mod backup_status;
mod builds;
mod cdn;
mod deploy;
mod disk_backup;
mod dns;
mod domain_routing;
mod domains;
mod earlier_vms;
mod errors;
pub(crate) mod git;
mod l4;
mod mail;
mod mail_approval;
mod mail_backup;
mod mail_client_setup;
mod mail_keys;
mod mail_marketing;
mod mail_operator;
mod mail_outbound;
mod mail_platform_domain;
mod mailbox_access;
mod mailbox_enable;
mod mailbox_export;
mod mailbox_held;
mod mailbox_off;
mod mailbox_restored;
mod mailbox_server_names;
mod mailbox_setup;
mod mailbox_disks;
mod mailbox_upgrade;
mod first_mailbox;
mod mailboxes;
mod objectstore_hooks;
mod project_delete;
mod projects;
mod quota;
mod restart;
mod rollback;
mod secrets;
mod served;
mod signups;
mod slow_tier_stats;
mod slow_tier_usage;
mod static_edge;
mod state;
mod storage_sidecars;
mod tenant_bucket;
mod tenant_quota;

pub use access_keys::*;
pub use accounts::*;
use activation::*;
pub use auth_keys::*;
pub use backup_status::BackupBoard;
pub use builds::*;
pub use deploy::*;
pub use dns::*;
use domain_routing::*;
pub use domains::*;
pub use earlier_vms::{EarlierMoveError, EarlierVmsOnHost};
pub use errors::*;
use git::*;
use l4::*;
use mail::*;
pub use mailbox_server_names::{load_server_names, server_names_loop};
pub use mailbox_export::{ExportNotBegun, ExportRequest, ExportStatus, MailExport};
pub use mail::{MailDomainResponse, MailVerifyResponse, TenantDnsRecord};
use mail_approval::*;
use mail_keys::*;
use mail_marketing::*;
use mail_outbound::*;
pub use objectstore_hooks::{
    FilesBackup, HookFuture, LoopStatus, ObjectStoreHooks, SlowTierLoops, SlowTierStats, SlowUsage,
    WaitingRefused,
};
pub use project_delete::retry_pending_project_deletes;
use project_delete::*;
pub use projects::*;
pub use quota::*;
use restart::*;
pub use restart::{RestartRefused, restart_unresponsive};
pub use rollback::*;
pub use secrets::*;
use served::*;
pub use served::{DeployCommit, rebuild_served_deployments};
pub use state::*;
use storage_sidecars::*;
pub use tenant_bucket::TenantBucket;
pub use tenant_quota::*;
pub(crate) use mailbox_setup::caller;

pub fn router(state: Arc<AppState>, platform_domain: String) -> Router {
    let cors = CorsLayer::new()
        .allow_origin([
            format!("https://console.{platform_domain}")
                .parse::<HeaderValue>()
                .unwrap(),
            format!("https://{platform_domain}")
                .parse::<HeaderValue>()
                .unwrap(),
            format!("https://www.{platform_domain}")
                .parse::<HeaderValue>()
                .unwrap(),
            "http://localhost:3000".parse::<HeaderValue>().unwrap(),
        ])
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([hyper::header::AUTHORIZATION, hyper::header::CONTENT_TYPE])
        .max_age(std::time::Duration::from_secs(86400));

    let to_the_end = middleware::from_fn(finish_without_client);
    let authenticated = Router::new()
        .route("/projects", get(list_projects).post(create_project))
        .route(
            "/projects/{id}",
            get(get_project).merge(delete(delete_project).layer(to_the_end.clone())),
        )
        .route(
            "/projects/{id}/deploy",
            post(deploy).layer(to_the_end.clone()),
        )
        .route("/projects/{id}/build", post(build))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024 * 1024))
        .route("/projects/{id}/builds", get(list_builds))
        .route("/projects/{id}/builds/{build_id}", get(get_build))
        .route("/projects/{id}/secrets", get(list_secrets).post(set_secret))
        .route(
            "/projects/{id}/secrets/{key}",
            axum::routing::delete(delete_secret),
        )
        .route(
            "/projects/{id}/access-keys",
            get(list_access_keys).post(issue_access_key),
        )
        .route(
            "/projects/{id}/access-keys/{akid}",
            axum::routing::delete(revoke_access_key),
        )
        .route(
            "/projects/{id}/db-keys",
            get(list_db_keys).post(issue_db_key),
        )
        .route(
            "/projects/{id}/db-keys/{akid}",
            axum::routing::delete(revoke_db_key),
        )
        .route(
            "/projects/{id}/auth/keys",
            get(list_auth_keys).post(issue_auth_key),
        )
        .route(
            "/projects/{id}/auth/keys/{key_id}",
            axum::routing::delete(revoke_auth_key),
        )
        .route("/projects/{id}/auth/rotate", post(rotate_auth_key))
        .route("/projects/{id}/auth/signing-keys", get(list_signing_keys))
        // L4 (UDP/TCP) ingress ports: owner lists allocations; a platform admin pins a
        // fixed external port (`X-Admin-Token`). See docs/managed-l4-udp-ingress-design.md.
        .route("/projects/{id}/l4", get(list_l4_ports).post(pin_l4_port))
        .route(
            "/projects/{id}/db/backups",
            get(list_db_backups).post(trigger_db_backup),
        )
        .route(
            "/projects/{id}/db/restore",
            get(last_db_restore).post(restore_db_backup),
        )
        .route("/projects/{id}/db/query", post(db_query))
        .route(
            "/projects/{id}/db/schema",
            get(db_schema).merge(post(db_schema_apply).layer(to_the_end.clone())),
        )
        .route("/projects/{id}/db/status", get(db_status))
        .route("/projects/{id}/db/rewrite-covers", post(db_rewrite_covers))
        .route(
            "/projects/{id}/db/dedicated",
            delete(drop_dedicated_db).layer(to_the_end.clone()),
        )
        .route("/projects/{id}/repo", get(get_repo_trigger_status))
        .route(
            "/projects/{id}/repo/git-token",
            post(mint_git_token).delete(revoke_git_token),
        )
        .route("/projects/{id}/logs", get(get_project_logs))
        .route("/projects/{id}/deployments", get(list_deployments))
        .route(
            "/projects/{id}/rollback",
            post(rollback).layer(to_the_end.clone()),
        )
        .route("/projects/{id}/restart", post(restart).layer(to_the_end.clone()))
        .route("/projects/{id}/status", get(get_project_status))
        .route("/projects/{id}/usage", get(get_project_usage))
        .route(
            "/projects/{id}/slow-tier",
            get(slow_tier_usage::get_project_slow_tier),
        )
        .route("/projects/{id}/backup", get(backup::get_project_backup))
        .route(
            "/projects/{id}/backup/disk",
            post(disk_backup::set_project_disk_backup),
        )
        .route(
            "/projects/{id}/backup/waiting",
            get(backup::get_project_backup_waiting),
        )
        .route(
            "/projects/{id}/quota",
            get(get_project_quota).post(set_project_quota),
        )
        .route(
            "/projects/{id}/l4/limits",
            get(get_project_l4_limits)
                .post(set_project_l4_limits)
                .delete(clear_project_l4_limits),
        )
        .route(
            "/tenants/{tenant_id}/quota",
            get(get_tenant_quota).post(set_tenant_quota),
        )
        .route("/projects/{id}/domains", get(list_domains).post(add_domain))
        .route(
            "/projects/{id}/domains/{domain}/verify",
            post(verify_domain),
        )
        .route(
            "/projects/{id}/domains/{domain}",
            axum::routing::delete(remove_domain),
        )
        .route(
            "/projects/{id}/mail/domains",
            get(list_mail_domains).post(add_mail_domain),
        )
        .route(
            "/projects/{id}/mail/domains/{domain}",
            delete(remove_mail_domain),
        )
        .route(
            "/projects/{id}/mail/domains/{domain}/verify",
            post(verify_mail_domain),
        )
        .route(
            "/projects/{id}/mail/domains/{domain}/rotate",
            post(rotate_mail_dkim),
        )
        .route(
            "/projects/{id}/mail/keys",
            get(list_mail_keys).post(create_mail_key),
        )
        .route("/projects/{id}/mail/keys/{key_id}", delete(revoke_mail_key))
        .route(
            "/projects/{id}/mail/approval",
            get(get_mail_approval).post(request_mail_approval),
        )
        .route(
            "/projects/{id}/mail/approval/approve",
            post(admin_approve_mail),
        )
        .route(
            "/projects/{id}/mail/approval/revoke",
            post(admin_revoke_mail),
        )
        .route(
            "/projects/{id}/mail/outbound",
            get(get_mail_outbound).post(request_mail_outbound),
        )
        .route(
            "/projects/{id}/mail/outbound/approve",
            post(admin_approve_mail_outbound),
        )
        .route(
            "/projects/{id}/mail/outbound/pause",
            post(admin_pause_mail_outbound),
        )
        .route(
            "/projects/{id}/mail/outbound/unpause",
            post(admin_unpause_mail_outbound),
        )
        .route("/projects/{id}/mail/log", get(list_mail_log))
        .route("/projects/{id}/mail/events", get(list_mail_events))
        .route(
            "/projects/{id}/mail/suppressions",
            get(list_mail_suppressions),
        )
        .route(
            "/projects/{id}/mail/suppressions/{address}",
            delete(remove_mail_suppression),
        )
        .route(
            "/projects/{id}/mail/suppressions/{address}/lift",
            post(admin_lift_mail_suppression),
        )
        .merge(mailboxes::routes())
        .merge(mail_platform_domain::routes())
        .merge(cdn::routes().layer(to_the_end))
        .route("/mail/approvals", get(admin_list_mail_approvals))
        .route("/mail/outbound", get(admin_list_mail_outbound))
        .route("/mail/pause", post(admin_global_mail_pause))
        .route("/mail/digest", get(admin_mail_digest))
        .merge(static_edge::routes())
        .merge(earlier_vms::routes())
        .route(
            "/slow-tier/stats",
            get(slow_tier_stats::admin_slow_tier_stats),
        )
        .route("/backup/status", get(backup_status::admin_backup_status))
        .route("/me", get(get_me))
        .route("/me/token", post(generate_new_token))
        .route("/me/token/replace", post(api_tokens::replace_token))
        .route("/me/password", post(change_password))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth));

    let public = Router::new()
        .route("/init", post(init_platform))
        .route("/register", post(register))
        .route("/login", post(login))
        .route("/health", get(api_health))
        .route("/cli", get(cli_version))
        // For the check outside the server, which holds a token for this alone.
        .route("/backup/watch", get(backup_status::backup_watch));

    // Connected-repo build trigger (build · D). Self-authenticates via an HTTP
    // Basic per-project git-push token, so it must NOT sit behind the Bearer
    // `require_auth` layer, and it carries no `DefaultBodyLimit` —
    // `git-receive-pack` enforces its own streamed pack cap + concurrency bound.
    let triggers = Router::new()
        .route("/git/{id}/info/refs", get(git_info_refs))
        .route("/git/{id}/git-receive-pack", post(git_receive_pack));

    // Not there at all while mailboxes are off: every path answers as if this didn't exist.
    let programs = if state.mailboxes {
        mail_client_setup::routes()
    } else {
        Router::new()
    };

    Router::new()
        .merge(authenticated)
        .merge(public)
        .merge(triggers)
        .merge(mailbox_setup::routes())
        .merge(programs)
        .layer(cors)
        .with_state(state)
}

/// Run a request that moves a project's `live` or its VMs to its end even if the client hangs up.
/// Dropped halfway, a refused deploy would stay live, a VM would run without its route, and the
/// deploy lock would be free while the server still works on the VM.
async fn finish_without_client(req: Request, next: Next) -> Response {
    let done = tokio::spawn(next.run(req)).await;
    done.unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[cfg(test)]
mod cdn_tests;
#[cfg(test)]
mod delete_race_tests;
#[cfg(test)]
mod domain_routing_tests;
#[cfg(test)]
mod hang_up_tests;
#[cfg(test)]
mod push_queue_tests;
#[cfg(test)]
mod mail_approval_tests;
#[cfg(test)]
mod mail_backup_tests;
#[cfg(test)]
mod mail_client_setup_tests;
#[cfg(test)]
mod mail_operator_tests;
#[cfg(test)]
mod mail_outbound_tests;
#[cfg(test)]
mod mail_tests;
#[cfg(test)]
mod mailbox_access_tests;
#[cfg(test)]
mod mailbox_export_tests;
#[cfg(test)]
mod mailbox_held_tests;
#[cfg(test)]
mod mailbox_off_tests;
#[cfg(test)]
mod mailbox_server_names_tests;
#[cfg(test)]
mod mailbox_upgrade_tests;
#[cfg(test)]
mod mailboxes_tests;
#[cfg(test)]
mod mail_platform_domain_tests;
#[cfg(test)]
mod tests;

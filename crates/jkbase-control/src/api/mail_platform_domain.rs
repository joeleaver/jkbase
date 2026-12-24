//! The grant of mail as the platform's own domain (docs/managed-mailboxes-design.md §9): by an
//! operator, to one project at a time. Ordinary calls refuse that domain for everybody, its holder
//! included; the rules are the store's ([`Store::grant_platform_mail_domain`]).
//!
//! It accepts no address, publishes nothing at `<platform>` and sends nothing by itself: the answer
//! lists the records the operator adds by hand, and the holder's `mail domain verify` checks them.

use super::mail::{MailDomainResponse, mail_domain_response, mail_internal};
use super::*;
use crate::store::{MailDomain, PlatformMailGrant};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformDomainBody {
    pub project: String,
}

/// Who holds the platform's domain, and its records.
#[derive(Serialize)]
pub struct PlatformDomainStatus {
    pub project_id: String,
    pub tenant_id: String,
    #[serde(flatten)]
    pub mail: MailDomainResponse,
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/admin/mail/platform-domain",
            get(show_platform_domain).post(grant_platform_domain),
        )
        .route(
            "/admin/mail/platform-domain/{project}",
            delete(withdraw_platform_domain),
        )
        .layer(DefaultBodyLimit::max(4 * 1024))
}

fn platform(state: &AppState) -> String {
    jkbase_common::routing::normalize_host(&state.platform_domain)
}

fn status(state: &AppState, md: MailDomain, code: StatusCode) -> Response {
    let (project_id, tenant_id) = (md.project_id.clone(), md.tenant_id.clone());
    match mail_domain_response(state, md) {
        Ok(mail) => {
            let s = PlatformDomainStatus {
                project_id,
                tenant_id,
                mail,
            };
            (code, Json(s)).into_response()
        }
        Err(e) => mail_internal(e),
    }
}

/// `GET /admin/mail/platform-domain`
async fn show_platform_domain(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.store.platform_mail_holder(&platform(&state)) {
        Ok(Some(md)) => status(&state, md, StatusCode::OK),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: "no project has the platform's domain".into(),
            }),
        )
            .into_response(),
        Err(e) => mail_internal(e),
    }
}

/// `POST /admin/mail/platform-domain {project}`. Repeating it answers the same.
async fn grant_platform_domain(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<PlatformDomainBody>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let platform = platform(&state);
    let suffix = state.mail.guard.suffix();
    // jkbase's own mail zone never sends as a project, so the grant would do nothing there.
    if !platform.contains('.') || platform == suffix || platform.ends_with(&format!(".{suffix}")) {
        return bad_request(format!("'{platform}' can't have mailboxes"));
    }
    let Some(needs) = &state.needs_file else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorResponse {
                error: "this server has no list of needs to record the grant in".into(),
            }),
        )
            .into_response();
    };
    let now = auth::timestamp();
    let granted = state
        .store
        .grant_platform_mail_domain(&platform, &b.project, needs, now);
    match granted {
        Ok(PlatformMailGrant::Granted(md)) => {
            // Loud on purpose: whoever has this can write as the platform.
            tracing::warn!(project = %md.project_id, tenant = %md.tenant_id, domain = %platform,
                dom_id = %md.dom_id, "PLATFORM MAIL DOMAIN GRANTED");
            status(&state, md, StatusCode::CREATED)
        }
        Ok(PlatformMailGrant::Already(md)) => status(&state, md, StatusCode::OK),
        Ok(PlatformMailGrant::HeldBy(p)) => conflict(format!(
            "project '{p}' has '{platform}': withdraw it there first"
        )),
        Ok(PlatformMailGrant::ProjectGone) => project_not_found(&b.project),
        Ok(PlatformMailGrant::NotApproved) => mail_not_approved(&b.project),
        Ok(PlatformMailGrant::InTheWay) => {
            conflict(format!("'{platform}' is registered as something else"))
        }
        Err(e) => mail_internal(e),
    }
}

/// `DELETE /admin/mail/platform-domain/{project}`: named, so that nobody takes it from a project
/// they didn't mean. Its keys are destroyed.
async fn withdraw_platform_domain(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(project): Path<String>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let platform = platform(&state);
    match state
        .store
        .withdraw_platform_mail_domain(&platform, &project, auth::timestamp())
    {
        Ok(true) => {
            tracing::warn!(project = %project, domain = %platform, "PLATFORM MAIL DOMAIN WITHDRAWN");
            state.mail.changed();
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => conflict(format!("project '{project}' doesn't have '{platform}'")),
        Err(e) => mail_internal(e),
    }
}

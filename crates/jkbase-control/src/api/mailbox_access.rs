//! Who gets into a mailbox: its app passwords and its setup link, and what a mail program is to be
//! told (docs/managed-mailboxes-design.md §4.4, §8.3).
//!
//! **An app password is in one answer, once,** and a setup link's secret too: neither is in a log
//! or an error, and no cache may keep the answer.

use super::mailbox_server_names::{hosts_for, hosts_of_project};
use super::mailboxes::{Gives, change, not_available, not_enabled, refusal};
use super::*;
use crate::mail::client_setup::{MailHosts, PORTS};
use crate::store::{
    AppPasswordState, By, Mailbox, MailboxPlane, MailboxRefusal, app_password_name,
};

#[derive(Serialize)]
pub struct AppPasswordStatus {
    /// Names it in a request to revoke it.
    pub tag: String,
    pub name: String,
    /// `active` | `revoked` | `lost`: the mail server hasn't it any more, as after a restore.
    pub state: AppPasswordState,
    pub created_unix: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddPasswordBody {
    pub name: String,
}

/// One server name and port, as a mail program asks for them.
#[derive(Serialize, Clone)]
pub struct MailServer {
    pub host: String,
    pub port: u16,
    /// `tls` | `starttls`.
    pub security: &'static str,
}

/// The user name is the mailbox's address.
#[derive(Serialize, Clone)]
pub struct ClientSettings {
    pub imap: MailServer,
    pub smtp: MailServer,
    /// For programs that can't do the other.
    pub smtp_starttls: MailServer,
}

#[derive(Serialize)]
pub struct NewPasswordAnswer {
    pub tag: String,
    pub name: String,
    pub address: String,
    /// Shown this once; nobody can look it up later.
    pub password: String,
    pub settings: ClientSettings,
}

#[derive(Serialize)]
pub struct SetupLinkAnswer {
    pub url: String,
    pub expires_unix: u64,
}

/// A setup link that nobody has used yet. Its secret was in the answer that made it alone.
#[derive(Serialize)]
pub struct SetupLinkStatus {
    pub created_unix: u64,
    pub expires_unix: u64,
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/projects/{id}/mail/mailboxes/{address}/passwords",
            get(list_passwords).post(add_password),
        )
        .route(
            "/projects/{id}/mail/mailboxes/{address}/passwords/{tag}",
            delete(revoke_password),
        )
        .route(
            "/projects/{id}/mail/mailboxes/{address}/setup-link",
            get(open_setup_link)
                .post(make_setup_link)
                .delete(cancel_setup_link),
        )
        .route("/projects/{id}/mail/client-settings", get(client_settings))
}

/// An answer with a secret in it.
pub(super) fn unkept(answer: impl IntoResponse) -> Response {
    ([(axum::http::header::CACHE_CONTROL, "no-store")], answer).into_response()
}

pub(super) fn platform(state: &AppState) -> String {
    jkbase_common::routing::normalize_host(&state.platform_domain)
}

/// The name of the plane's servers that always works, for all protocols.
pub(super) fn mail_host(state: &AppState, mbx_id: &str) -> String {
    format!("{mbx_id}.mail.{}", platform(state))
}

fn settings_at(hosts: &MailHosts) -> ClientSettings {
    let at = |host: &str, port, security| MailServer {
        host: host.into(),
        port,
        security,
    };
    ClientSettings {
        imap: at(&hosts.imap, PORTS.imaps, "tls"),
        smtp: at(&hosts.smtp, PORTS.submissions, "tls"),
        smtp_starttls: at(&hosts.smtp, PORTS.submission, "starttls"),
    }
}

/// The project's plane and the mailbox at `address`, for its owner.
pub(super) fn mailbox_at(
    state: &AppState,
    tenant: &Tenant,
    id: &str,
    address: &str,
) -> Result<(MailboxPlane, Mailbox), Box<Response>> {
    if !owns_project(state, tenant, id) {
        return Err(project_not_found(id).into());
    }
    let plane = state
        .store
        .mailbox_plane(id)
        .map_err(|e| Box::new(internal_error(e)))?;
    let plane = plane.ok_or_else(|| Box::new(not_enabled(id)))?;
    let rows = state
        .store
        .list_mailboxes(id)
        .map_err(|e| Box::new(internal_error(e)))?;
    let mut rows = rows.unwrap_or_default().into_iter();
    // Written as the changes take it.
    let address = jkbase_common::mail_address::canonical_address(address);
    let row = rows.find(|m| Some(&m.address) == address.as_ref());
    let row = row.ok_or_else(|| Box::new(refusal(id, MailboxRefusal::NotFound)))?;
    Ok((plane, row))
}

/// `GET /projects/{id}/mail/mailboxes/{address}/passwords`: by name, never the password.
async fn list_passwords(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    match mailbox_at(&state, &tenant, &id, &address) {
        Ok((_, m)) => {
            let status = |p: crate::store::AppPassword| AppPasswordStatus {
                tag: p.tag,
                name: p.name,
                state: p.state,
                created_unix: p.created_unix,
            };
            Json(m.passwords.into_iter().map(status).collect::<Vec<_>>()).into_response()
        }
        Err(e) => *e,
    }
}

/// Have the mail server make one, to the end whether or not the client is still there.
pub(super) async fn make_password(
    state: &Arc<AppState>,
    mbx_id: &str,
    what: PasswordRequest,
) -> Result<NewPasswordAnswer, PasswordError> {
    let Some(access) = state.mail_access.get() else {
        return Err(PasswordError::Unavailable);
    };
    let made = access.add_password(what).await?;
    let domain = made.address.rsplit_once('@').map_or("", |(_, d)| d);
    let settings = settings_at(&hosts_for(state, mbx_id, domain));
    Ok(NewPasswordAnswer {
        tag: made.tag,
        name: made.name,
        address: made.address,
        password: made.secret,
        settings,
    })
}

/// `POST /projects/{id}/mail/mailboxes/{address}/passwords`
async fn add_password(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, address)): Path<(String, String)>,
    Json(b): Json<AddPasswordBody>,
) -> Response {
    let (plane, m) = match mailbox_at(&state, &tenant, &id, &address) {
        Ok(found) => found,
        Err(e) => return *e,
    };
    if !state.mailboxes {
        return not_available();
    }
    let name = match m
        .can_have_password()
        .and_then(|()| app_password_name(&b.name))
    {
        Ok(name) => name,
        Err(r) => return refusal(&id, r),
    };
    let what = PasswordRequest {
        project_id: id.clone(),
        tenant_id: tenant.id.clone(),
        operator: state.is_admin_request(&headers),
        mailbox_id: m.id,
        name,
    };
    let task = tokio::spawn(async move { make_password(&state, &plane.mbx_id, what).await });
    match task.await {
        Ok(Ok(made)) => unkept(Json(made)),
        Ok(Err(PasswordError::Refused(r))) => refusal(&id, r),
        Ok(Err(PasswordError::Unavailable)) => mail_server_away(),
        Err(e) => internal_error(e),
    }
}

pub(super) fn mail_server_away() -> Response {
    super::mailboxes::answer(
        StatusCode::SERVICE_UNAVAILABLE,
        "the project's mail server doesn't answer now; no password was made, try again in a minute",
    )
}

/// `DELETE /projects/{id}/mail/mailboxes/{address}/passwords/{tag}`. From here on nobody signs in
/// with it; all mail programs of the project connect again.
async fn revoke_password(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, address, tag)): Path<(String, String, String)>,
) -> Response {
    let gives = Gives::Nothing;
    change(&state, &tenant, &headers, &id, gives, |by, _, now| {
        let s = &state.store;
        s.revoke_app_password(&id, by, &address, &tag, now)
    })
    .await
}

/// `POST /projects/{id}/mail/mailboxes/{address}/setup-link`: for whoever is to have the mailbox. A
/// new one ends the one before.
async fn make_setup_link(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    let (plane, _) = match mailbox_at(&state, &tenant, &id, &address) {
        Ok(found) => found,
        Err(e) => return *e,
    };
    if !state.mailboxes {
        return not_available();
    }
    let platform = platform(&state);
    let by = By {
        tenant_id: &tenant.id,
        platform_domain: &platform,
        operator: state.is_admin_request(&headers),
        first: None,
    };
    let (secret, now) = (
        crate::auth::generate_setup_secret(),
        crate::auth::timestamp(),
    );
    match state
        .store
        .offer_mailbox_setup(&id, by, &address, &secret, now)
    {
        Ok(Ok(m)) => unkept(Json(SetupLinkAnswer {
            // After the `#`: a browser sends that to nobody, so it is in no log on the way.
            url: format!(
                "https://api.{platform}/mail/setup#{}.{}.{secret}",
                plane.mbx_id, m.id
            ),
            expires_unix: m.setup.map_or(now, |l| l.expires_unix),
        })),
        Ok(Err(r)) => refusal(&id, r),
        Err(e) => internal_error(e),
    }
}

/// `GET /projects/{id}/mail/mailboxes/{address}/setup-link`: the open one, or `null`.
async fn open_setup_link(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    let m = match mailbox_at(&state, &tenant, &id, &address) {
        Ok((_, m)) => m,
        Err(e) => return *e,
    };
    let status = |l: &crate::store::SetupLink| SetupLinkStatus {
        created_unix: l.created_unix,
        expires_unix: l.expires_unix,
    };
    Json(m.open_setup(crate::auth::timestamp()).map(status)).into_response()
}

/// `DELETE /projects/{id}/mail/mailboxes/{address}/setup-link`. Whoever used it first keeps the
/// password they got: then this finds none.
async fn cancel_setup_link(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    let by = By {
        tenant_id: &tenant.id,
        platform_domain: &platform(&state),
        operator: state.is_admin_request(&headers),
        first: None,
    };
    let now = crate::auth::timestamp();
    match state.store.cancel_mailbox_setup(&id, by, &address, now) {
        Ok(Ok(true)) => Json(serde_json::json!({ "cancelled": true })).into_response(),
        Ok(Ok(false)) => super::mailboxes::answer(
            StatusCode::NOT_FOUND,
            "no setup link is open: it was used or withdrawn, or has expired; if it was used, its \
             password is in the mailbox's list",
        ),
        Ok(Err(r)) => refusal(&id, r),
        Err(e) => internal_error(e),
    }
}

/// `GET /projects/{id}/mail/client-settings`
async fn client_settings(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    match state.store.mailbox_plane(&id) {
        Ok(Some(p)) => match hosts_of_project(&state, &p.mbx_id) {
            Ok(hosts) => Json(settings_at(&hosts)).into_response(),
            Err(e) => internal_error(e),
        },
        Ok(None) => not_enabled(&id),
        Err(e) => internal_error(e),
    }
}

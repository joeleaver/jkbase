//! Managed mailboxes: the plane, its mailboxes and their log (docs/managed-mailboxes-design.md
//! §10). Two levels of say: an operator approves mail for a project, and the project's owner makes
//! mailboxes within the limits. Every rule is the store's ([`crate::store::MailboxRefusal`]); here
//! are only ownership, the switch and the words. An operator who owns the project sends the token
//! along to give the names on the platform's own domain that only an operator gives.
//!
//! **Off until this build can take mail for them** ([`AppState::mailboxes`]): what would give a
//! project something it can't use answers 503. Reading and deleting work even so.

use super::*;
use crate::store::{
    By, Mailbox, MailboxChange, MailboxChangeEntry, MailboxPlane, MailboxRefusal, MailboxState,
    PlaneEnable, PlaneState,
};

#[derive(Serialize)]
pub struct PlaneStatus {
    /// `off` | `starting` | `on` | `upgrading` | `revoked` | `failed` | `unknown`.
    pub state: PlaneState,
    pub max_mailboxes: usize,
    pub created_unix: u64,
}

/// The operator's view.
#[derive(Serialize)]
pub struct AdminPlaneStatus {
    pub project_id: String,
    pub tenant_id: String,
    pub mbx_id: String,
    #[serde(flatten)]
    pub status: PlaneStatus,
    pub layer: Option<String>,
    pub reserved_mem_mib: u32,
    pub disk_bytes: u64,
    /// Not deleted ones; `None` if a row can't be read.
    pub mailboxes: Option<usize>,
}

#[derive(Serialize)]
pub struct MailboxStatus {
    pub address: String,
    pub aliases: Vec<String>,
    /// `active` | `suspended` | `deleted` | `unknown`.
    pub state: MailboxState,
    /// The mail server hasn't all of this yet.
    pub pending: bool,
    pub quota_bytes: u64,
    pub used_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_unix: Option<u64>,
    /// When a deleted mailbox's mail is destroyed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purge_unix: Option<u64>,
    pub created_unix: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddMailboxBody {
    pub address: String,
    #[serde(default)]
    pub quota_bytes: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ChangeMailboxBody {
    #[serde(default)]
    pub quota_bytes: Option<u64>,
    #[serde(default)]
    pub suspended: Option<bool>,
    #[serde(default)]
    pub add_aliases: Vec<String>,
    #[serde(default)]
    pub remove_aliases: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailboxLimitsBody {
    pub max_mailboxes: usize,
}

#[derive(Deserialize)]
pub struct ChangesQuery {
    #[serde(default)]
    pub limit: Option<usize>,
}

fn plane_status(p: &MailboxPlane) -> PlaneStatus {
    PlaneStatus {
        state: p.state,
        max_mailboxes: p.max_mailboxes,
        created_unix: p.created_unix,
    }
}

fn status_of(m: &Mailbox) -> MailboxStatus {
    MailboxStatus {
        address: m.address.clone(),
        aliases: m.aliases.clone(),
        state: m.state,
        pending: m.pending(),
        quota_bytes: m.quota_bytes,
        used_bytes: m.used_bytes,
        used_unix: m.used_unix,
        purge_unix: m.purge_unix(),
        created_unix: m.created_unix,
    }
}

fn answer(status: StatusCode, error: impl Into<String>) -> Response {
    let error = error.into();
    (status, Json(ErrorResponse { error })).into_response()
}

fn not_available() -> Response {
    answer(
        StatusCode::SERVICE_UNAVAILABLE,
        "managed mailboxes aren't available yet",
    )
}

fn not_enabled(id: &str) -> Response {
    answer(
        StatusCode::NOT_FOUND,
        format!("project '{id}' has no mailboxes (jkbase mail mailboxes enable)"),
    )
}

fn mib(b: u64) -> u64 {
    b >> 20
}

fn refusal(id: &str, r: MailboxRefusal) -> Response {
    use MailboxRefusal::*;
    let conflict = |e: String| answer(StatusCode::CONFLICT, e);
    match r {
        ProjectGone => project_not_found(id),
        NotApproved => mail_not_approved(id),
        NotEnabled => not_enabled(id),
        NotFound => answer(StatusCode::NOT_FOUND, "no such mailbox"),
        BadAddress(a) => bad_request(format!(
            "'{a}' can't be used here: lowercase letters, digits, '.', '_' and '-' before the @; \
             postmaster and abuse only as aliases"
        )),
        // The same answer whether nobody has the domain or another customer does.
        NotOurDomain(d) => conflict(format!(
            "'{d}' is not a verified mail domain of this project (jkbase mail domain add {d})"
        )),
        Taken(a) => conflict(format!("'{a}' belongs to another mailbox of this project")),
        Exists => conflict("the mailbox exists, with another quota".into()),
        Deleted => {
            conflict("the mailbox is deleted; it can be brought back until its purge".into())
        }
        PurgeDue => conflict("the mailbox was deleted too long ago to be brought back".into()),
        TooMany(max) => conflict(format!(
            "the project can have {max} mailboxes; an operator can raise that"
        )),
        TooManyDeleted => conflict("too many deleted mailboxes still wait for their purge".into()),
        TooManyAliases => conflict(format!(
            "a mailbox can have {} aliases, and postmaster and abuse of the domains it is on",
            Store::MAX_MAILBOX_ALIASES
        )),
        QuotaRange => bad_request(format!(
            "a mailbox's quota is {} MiB to {} MiB",
            mib(Store::MIN_MAILBOX_QUOTA),
            mib(Store::MAX_MAILBOX_QUOTA)
        )),
        OverStorage { others, max } => conflict(format!(
            "the project's storage quota is {} MiB, and its other mailboxes have {} MiB of it, \
             deleted ones that can still come back included",
            mib(max),
            mib(others)
        )),
        OperatorOnly(a) => answer(
            StatusCode::FORBIDDEN,
            format!("'{a}' speaks for the platform: only an operator gives it"),
        ),
        RoleNeeded(a) => conflict(format!(
            "mail to '{a}' must reach somebody: add it to another mailbox first"
        )),
        Unknown => conflict("the mailbox was last changed by a newer version of jkbase".into()),
    }
}

/// Every route here, behind the API's own sign-in.
pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/projects/{id}/mail/plane",
            get(get_mailbox_plane).post(enable_mailbox_plane),
        )
        .route(
            "/projects/{id}/mail/mailboxes",
            get(list_mailboxes).post(add_mailbox),
        )
        .route(
            "/projects/{id}/mail/mailboxes/{address}",
            delete(delete_mailbox).patch(change_mailbox),
        )
        .route(
            "/projects/{id}/mail/mailboxes/{address}/restore",
            post(restore_mailbox),
        )
        .route("/projects/{id}/mail/changes", get(list_mailbox_changes))
        .route("/admin/mail/planes", get(admin_list_planes))
        .route(
            "/admin/mail/planes/{id}/limits",
            post(admin_set_mailbox_limits),
        )
        // A change is a few addresses.
        .layer(DefaultBodyLimit::max(64 * 1024))
}

/// `GET /projects/{id}/mail/plane`
pub(super) async fn get_mailbox_plane(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    match state.store.mailbox_plane(&id) {
        Ok(Some(p)) => Json(plane_status(&p)).into_response(),
        Ok(None) => not_enabled(&id),
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/plane`: give the project mailboxes. Repeating it changes nothing.
pub(super) async fn enable_mailbox_plane(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    if !state.mailboxes {
        return not_available();
    }
    let now = crate::auth::timestamp();
    match state.store.enable_mailboxes(&id, &tenant.id, now) {
        Ok(PlaneEnable::Enabled(p) | PlaneEnable::Already(p)) => {
            Json(plane_status(&p)).into_response()
        }
        Ok(PlaneEnable::ProjectGone) => project_not_found(&id),
        Ok(PlaneEnable::NotApproved) => mail_not_approved(&id),
        Err(e) => internal_error(e),
    }
}

/// `GET /projects/{id}/mail/mailboxes`: deleted ones included, until their purge.
pub(super) async fn list_mailboxes(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    match state.store.list_mailboxes(&id) {
        Ok(Some(l)) => Json(l.iter().map(status_of).collect::<Vec<_>>()).into_response(),
        Ok(None) => not_enabled(&id),
        Err(e) => internal_error(e),
    }
}

/// What every change does around its rule. `gives`: it would give the project something.
fn change(
    state: &AppState,
    tenant: &Tenant,
    headers: &HeaderMap,
    id: &str,
    gives: bool,
    rule: impl FnOnce(By, u64) -> anyhow::Result<Result<Mailbox, MailboxRefusal>>,
) -> Response {
    if !owns_project(state, tenant, id) {
        return project_not_found(id);
    }
    if gives && !state.mailboxes {
        return not_available();
    }
    let by = By {
        tenant_id: &tenant.id,
        platform_domain: &jkbase_common::routing::normalize_host(&state.platform_domain),
        operator: state.is_admin_request(headers),
    };
    match rule(by, crate::auth::timestamp()) {
        Ok(Ok(m)) => Json(status_of(&m)).into_response(),
        Ok(Err(r)) => refusal(id, r),
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/mailboxes`
pub(super) async fn add_mailbox(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(b): Json<AddMailboxBody>,
) -> Response {
    change(&state, &tenant, &headers, &id, true, |by, now| {
        let s = &state.store;
        s.add_mailbox(&id, by, &b.address, b.quota_bytes, now)
    })
}

/// `PATCH /projects/{id}/mail/mailboxes/{address}`: all of it or nothing.
pub(super) async fn change_mailbox(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, address)): Path<(String, String)>,
    Json(b): Json<ChangeMailboxBody>,
) -> Response {
    let c = MailboxChange {
        quota_bytes: b.quota_bytes,
        suspended: b.suspended,
        remove_aliases: b.remove_aliases,
        add_aliases: b.add_aliases,
    };
    change(&state, &tenant, &headers, &id, true, |by, now| {
        let s = &state.store;
        s.change_mailbox(&id, by, &address, &c, now)
    })
}

/// `DELETE /projects/{id}/mail/mailboxes/{address}`: it can come back for 30 days.
pub(super) async fn delete_mailbox(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    change(&state, &tenant, &headers, &id, false, |by, now| {
        state.store.delete_mailbox(&id, by, &address, now)
    })
}

/// `POST /projects/{id}/mail/mailboxes/{address}/restore`
pub(super) async fn restore_mailbox(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    change(&state, &tenant, &headers, &id, true, |by, now| {
        state.store.restore_mailbox(&id, by, &address, now)
    })
}

/// `GET /projects/{id}/mail/changes?limit=`: who changed which mailbox, newest first.
pub(super) async fn list_mailbox_changes(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Query(q): Query<ChangesQuery>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    let limit = q.limit.unwrap_or(100).min(Store::MAILBOX_LOG_KEPT as usize);
    match state.store.mailbox_changes(&id, limit) {
        Ok(l) => Json::<Vec<MailboxChangeEntry>>(l).into_response(),
        Err(e) => internal_error(e),
    }
}

fn admin_status(state: &AppState, p: &MailboxPlane) -> AdminPlaneStatus {
    let count = |l: Vec<Mailbox>| {
        l.iter()
            .filter(|m| m.state != MailboxState::Deleted)
            .count()
    };
    let list = state.store.list_mailboxes(&p.project_id);
    AdminPlaneStatus {
        project_id: p.project_id.clone(),
        tenant_id: p.tenant_id.clone(),
        mbx_id: p.mbx_id.clone(),
        status: plane_status(p),
        layer: p.layer.clone(),
        reserved_mem_mib: p.reserved_mem_mib,
        disk_bytes: p.disk_bytes,
        mailboxes: list.ok().flatten().map(count),
    }
}

/// `GET /admin/mail/planes` (operator): every project with mailboxes.
pub(super) async fn admin_list_planes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.store.list_mailbox_planes() {
        Ok(l) => {
            let l: Vec<_> = l.iter().map(|p| admin_status(&state, p)).collect();
            Json(l).into_response()
        }
        Err(e) => internal_error(e),
    }
}

/// `POST /admin/mail/planes/{id}/limits` (operator): how many mailboxes project `id` may have.
pub(super) async fn admin_set_mailbox_limits(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(b): Json<MailboxLimitsBody>,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (max, ceiling) = (b.max_mailboxes, Store::MAX_MAILBOXES_CEILING);
    if !(1..=ceiling).contains(&max) {
        return bad_request(format!("max_mailboxes is 1 to {ceiling}"));
    }
    match state
        .store
        .set_max_mailboxes(&id, max, crate::auth::timestamp())
    {
        Ok(Some(p)) => Json(admin_status(&state, &p)).into_response(),
        Ok(None) => not_enabled(&id),
        Err(e) => internal_error(e),
    }
}

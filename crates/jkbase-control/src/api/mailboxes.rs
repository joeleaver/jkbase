//! Managed mailboxes: the plane, its mailboxes and their log (docs/managed-mailboxes-design.md
//! §10). Two levels of say: an operator approves mail for a project, and the project's owner makes
//! mailboxes within the limits. Every rule is the store's ([`crate::store::MailboxRefusal`]); here
//! are only ownership, the switch and the words. An operator who owns the project sends the token
//! along to give the names on the platform's own domain that only an operator gives.
//!
//! **Off until this build can take mail for them** ([`AppState::mailboxes`]): what would give a
//! project something it can't use answers 503. Reading and deleting work even so.

use super::git::data_dir;
use super::*;
use crate::store::{
    By, MailVmMemory, Mailbox, MailboxChange, MailboxChangeEntry, MailboxPlane, MailboxRefusal,
    MailboxState, PlaneEnable, PlaneState, QueueDropped, StepsFailure, Upgrade, UpgradeStep,
};
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_common::storage::{StorageInUse, storage_in_use};

#[derive(Serialize)]
pub struct PlaneStatus {
    /// `off` | `starting` | `on` | `upgrading` | `revoked` | `failed` | `unknown`.
    pub state: PlaneState,
    /// Whether this server has mailboxes on. While not, those there are get no mail, and what is
    /// held for them stays.
    pub available: bool,
    /// Its mail was put back from a copy, and isn't open yet: nobody can read or send any, and what
    /// arrives waits. What the restore changed: `GET .../mail/restore`.
    pub restoring: bool,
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
    /// Why it is `failed`.
    pub failure: Option<String>,
    pub layer: Option<String>,
    pub reserved_mem_mib: u32,
    /// The size its mail disk must have; `None` if a row can't be read.
    pub disk_mib: Option<u64>,
    /// Not deleted ones; `None` if a row can't be read.
    pub mailboxes: Option<usize>,
    /// It has mail on the platform's own domain, so it is upgraded before the others.
    pub platform_own: bool,
    /// How the nightly copies of its disk stand, with why the last try failed; `None` before it has a disk.
    pub backup: Option<jkbase_common::mail_backup::MailBackup>,
    /// The last upgrade of its mail server. `null`, not left out: by that a command line knows a
    /// server that can begin one.
    pub upgrade: Option<UpgradeStatus>,
    /// Its disk was put back from a copy, and the steps after that are outstanding: its mail server
    /// doesn't start until they are done.
    pub restore_unfinished: Option<RestoreStatus>,
    /// The disks that restores replaced; `None` if they can't be listed.
    pub kept_disks: Option<Vec<super::mailbox_disks::KeptDiskStatus>>,
}

#[derive(Serialize)]
pub struct RestoreStatus {
    pub restored_unix: u64,
    /// When the copy was taken.
    pub taken_unix: u64,
    /// The tries that failed so far. `null` too while none did.
    pub failure: Option<StepsFailure>,
    pub queue_dropped: Option<QueueDropped>,
}

/// How far an upgrade is, or how it ended. By whom the disk is found again is the store's alone.
#[derive(Serialize)]
pub struct UpgradeStatus {
    pub step: UpgradeStep,
    /// Also its name: a later one's is larger.
    pub begun_unix: u64,
    /// Why the old version serves. It may quote what a mail server said.
    pub why: Option<String>,
    /// With `went_back`: nothing was changed, the old version never stopped.
    pub refused: bool,
    /// With `went_back`: the new version serves all the same, it had passed its checks.
    pub new_stays: bool,
    /// Until when the disk of before is kept.
    pub kept_until_unix: Option<u64>,
}

/// The host's memory for mail VMs, for the operator.
#[derive(Serialize)]
pub struct MailBudget {
    pub budget_mib: u64,
    /// What one project takes.
    pub per_project_mib: u32,
    #[serde(flatten)]
    pub memory: MailVmMemory,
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
    /// When a deleted mailbox's mail is destroyed. Not told while nobody can say: until a restored
    /// disk serves, it can come back whatever its age.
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

pub(super) fn plane_status(p: &MailboxPlane, available: bool) -> PlaneStatus {
    PlaneStatus {
        state: p.state,
        available,
        restoring: p.in_restore(),
        max_mailboxes: p.max_mailboxes,
        created_unix: p.created_unix,
    }
}

/// `plane`: `m`'s own. Without it no date of a purge is told.
fn status_of(plane: Option<&MailboxPlane>, m: &Mailbox) -> MailboxStatus {
    MailboxStatus {
        address: m.address.clone(),
        aliases: m.aliases.clone(),
        state: m.state,
        pending: m.pending(),
        quota_bytes: m.quota_bytes,
        used_bytes: m.used_bytes,
        used_unix: m.used_unix,
        purge_unix: plane.and_then(|p| p.purge_unix(m)),
        created_unix: m.created_unix,
    }
}

pub(super) fn answer(status: StatusCode, error: impl Into<String>) -> Response {
    let error = error.into();
    (status, Json(ErrorResponse { error })).into_response()
}

pub(super) fn not_available() -> Response {
    answer(
        StatusCode::SERVICE_UNAVAILABLE,
        "managed mailboxes aren't available now",
    )
}

pub(super) fn not_enabled(id: &str) -> Response {
    answer(
        StatusCode::NOT_FOUND,
        format!("project '{id}' has no mailboxes (jkbase mail mailboxes enable)"),
    )
}

fn mib(b: u64) -> u64 {
    b >> 20
}

pub(super) fn refusal(id: &str, r: MailboxRefusal) -> Response {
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
        OverStorage {
            mail_disk,
            elsewhere,
            max,
        } => conflict(format!(
            "the project's storage quota is {} MiB: its mail disk would need {} MiB (512 MiB, and \
             1.25 times the quotas of all mailboxes, deleted ones that can still come back \
             included), and everything else has {} MiB",
            mib(max),
            mib(mail_disk),
            mib(elsewhere)
        )),
        OperatorOnly(a) => answer(
            StatusCode::FORBIDDEN,
            format!("'{a}' speaks for the platform: only an operator gives it"),
        ),
        First => first_mailbox::operator_only(),
        RoleNeeded(a) => conflict(format!(
            "mail to '{a}' must reach somebody: add it to another mailbox first"
        )),
        Suspended => conflict("the mailbox is suspended".into()),
        NotReady => answer(
            StatusCode::SERVICE_UNAVAILABLE,
            "the mail server is still making this mailbox; try again in a minute",
        ),
        BadPasswordName => {
            bad_request("a password's name is 1 to 64 letters, digits, spaces and plain signs")
        }
        TooManyPasswords => conflict(format!(
            "a mailbox can have {} app passwords; revoke one first",
            Store::MAX_APP_PASSWORDS
        )),
        NoSuchPassword => answer(StatusCode::NOT_FOUND, "no such app password"),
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
        .merge(super::mailbox_access::routes())
        .merge(super::mailbox_export::routes())
        .merge(super::mailbox_held::routes())
        .merge(super::mailbox_off::routes())
        .merge(super::mailbox_server_names::routes())
        .merge(super::mailbox_upgrade::routes())
        .merge(super::mailbox_disks::routes())
        .merge(super::mailbox_restored::routes())
        .route("/projects/{id}/mail/changes", get(list_mailbox_changes))
        .route("/admin/mail/planes", get(admin_list_planes))
        .route("/admin/mail/budget", get(admin_mail_budget))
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
        Ok(Some(p)) => Json(plane_status(&p, state.mailboxes)).into_response(),
        Ok(None) => not_enabled(&id),
        Err(e) => internal_error(e),
    }
}

/// `POST /projects/{id}/mail/plane`: give the project mailboxes. Repeating it changes nothing.
/// Until the platform's first mailbox it takes the operator's token too.
pub(super) async fn enable_mailbox_plane(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !owns_project(&state, &tenant, &id) {
        return project_not_found(&id);
    }
    if !state.mailboxes {
        return not_available();
    }
    let (budget, now) = (state.mail_vm_budget_mib, crate::auth::timestamp());
    let (store, operator) = (&state.store, state.is_admin_request(&headers));
    match store.enable_mailboxes_by(&id, &tenant.id, operator, budget, now) {
        Ok(PlaneEnable::Enabled(p)) => {
            // Its letters' stream at the provider.
            state.mail.changed();
            Json(plane_status(&p, state.mailboxes)).into_response()
        }
        Ok(PlaneEnable::Already(p)) => Json(plane_status(&p, state.mailboxes)).into_response(),
        Ok(PlaneEnable::ProjectGone) => project_not_found(&id),
        Ok(PlaneEnable::NotApproved) => mail_not_approved(&id),
        Ok(PlaneEnable::First) => first_mailbox::operator_enables(),
        // How full the host is, is the operator's to know: the customer hears what it hears when
        // the switch is off.
        Ok(PlaneEnable::NoRoom {
            reserved_mib,
            budget_mib,
        }) => {
            tracing::warn!(
                project = %id, reserved_mib, budget_mib, needs_mib = MAIL_VM_SHARE_MIB,
                "mailboxes refused: over --mail-vm-budget-mib"
            );
            not_available()
        }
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
    // The plane last: a restore that ended meanwhile then tells the later date.
    let list = state.store.list_mailboxes(&id);
    let plane = match state.store.mailbox_plane(&id) {
        Ok(p) => p,
        Err(e) => return internal_error(e),
    };
    match list {
        Ok(Some(l)) => {
            let l = l.iter().map(|m| status_of(plane.as_ref(), m));
            Json(l.collect::<Vec<_>>()).into_response()
        }
        Ok(None) => not_enabled(&id),
        Err(e) => internal_error(e),
    }
}

/// What a change may do to the project.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Gives {
    Nothing,
    Something,
    /// A larger mail disk, which its storage quota must have room for.
    Storage,
    /// That, and maybe the first mailbox of all.
    Mailbox,
}

/// What every change does around its rule.
pub(super) async fn change(
    state: &AppState,
    tenant: &Tenant,
    headers: &HeaderMap,
    id: &str,
    gives: Gives,
    rule: impl FnOnce(By, StorageInUse, u64) -> anyhow::Result<Result<Mailbox, MailboxRefusal>>,
) -> Response {
    if !owns_project(state, tenant, id) {
        return project_not_found(id);
    }
    if gives != Gives::Nothing && !state.mailboxes {
        return not_available();
    }
    let mut storage = StorageInUse::default();
    let mut first = None;
    if gives == Gives::Mailbox {
        first = match first_mailbox::may_be(state, headers).await {
            Ok(file) => file,
            Err(no) => return *no,
        };
    }
    if matches!(gives, Gives::Storage | Gives::Mailbox) {
        let (dir, project) = (data_dir(state).to_path_buf(), id.to_string());
        storage = match tokio::task::spawn_blocking(move || storage_in_use(&dir, &project)).await {
            Ok(s) => s,
            Err(e) => return internal_error(e),
        };
    }
    // Again, right before the write: the walk of the disk took a while, and the edge that runs now
    // must be one that can.
    if first.is_some() {
        first = match first_mailbox::may_be(state, headers).await {
            Ok(file) => file,
            Err(no) => return *no,
        };
    }
    let by = By {
        tenant_id: &tenant.id,
        platform_domain: &jkbase_common::routing::normalize_host(&state.platform_domain),
        operator: state.is_admin_request(headers),
        first,
    };
    match rule(by, storage, crate::auth::timestamp()) {
        Ok(Ok(m)) => {
            if first.is_some() {
                tracing::warn!(project = %id, address = %m.address, "FIRST MAILBOX: from now on \
                    no build of the server or the mail edge without mailboxes starts here");
            }
            // Written already; from here on it is only about how soon.
            if m.closing.is_some()
                && let Some(access) = state.mail_access.get()
            {
                access.close(id);
            }
            // It is done, so a plane that can't be read now is no error.
            let plane = state.store.mailbox_plane(id).ok().flatten();
            Json(status_of(plane.as_ref(), &m)).into_response()
        }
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
    change(
        &state,
        &tenant,
        &headers,
        &id,
        Gives::Mailbox,
        |by, storage, now| {
            let s = &state.store;
            s.add_mailbox(&id, by, &b.address, b.quota_bytes, storage, now)
        },
    )
    .await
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
    let gives = match c.quota_bytes {
        Some(_) => Gives::Storage,
        None => Gives::Something,
    };
    change(&state, &tenant, &headers, &id, gives, |by, storage, now| {
        let s = &state.store;
        s.change_mailbox(&id, by, &address, &c, storage, now)
    })
    .await
}

/// `DELETE /projects/{id}/mail/mailboxes/{address}`: it can come back for 30 days.
pub(super) async fn delete_mailbox(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    change(
        &state,
        &tenant,
        &headers,
        &id,
        Gives::Nothing,
        |by, _, now| state.store.delete_mailbox(&id, by, &address, now),
    )
    .await
}

/// `POST /projects/{id}/mail/mailboxes/{address}/restore`
pub(super) async fn restore_mailbox(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    headers: HeaderMap,
    Path((id, address)): Path<(String, String)>,
) -> Response {
    // Deleted, it still counted: it needs no more storage now.
    change(
        &state,
        &tenant,
        &headers,
        &id,
        Gives::Something,
        |by, _, now| state.store.restore_mailbox(&id, by, &address, now),
    )
    .await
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

fn upgrade_status(u: &Upgrade) -> UpgradeStatus {
    UpgradeStatus {
        step: u.step,
        begun_unix: u.begun_unix,
        why: u.why.clone(),
        refused: u.refused,
        new_stays: u.new_stays,
        kept_until_unix: u.kept_until_unix,
    }
}

/// The project that has mail on the platform's own domain.
fn platform_own(state: &AppState) -> anyhow::Result<Option<String>> {
    let platform = jkbase_common::routing::normalize_host(&state.platform_domain);
    let holder = state.store.platform_mail_holder(&platform)?;
    Ok(holder.map(|h| h.project_id))
}

/// `p` as the operator sees it.
pub(super) fn admin_answer(state: &AppState, status: StatusCode, p: &MailboxPlane) -> Response {
    match platform_own(state) {
        Ok(own) => (status, Json(admin_status(state, p, own.as_deref()))).into_response(),
        Err(e) => internal_error(e),
    }
}

fn admin_status(state: &AppState, p: &MailboxPlane, own: Option<&str>) -> AdminPlaneStatus {
    let count = |l: Vec<Mailbox>| {
        l.iter()
            .filter(|m| m.state != MailboxState::Deleted)
            .count()
    };
    let list = state.store.list_mailboxes(&p.project_id);
    let project = state.store.get_project(&p.project_id).ok().flatten();
    AdminPlaneStatus {
        project_id: p.project_id.clone(),
        tenant_id: p.tenant_id.clone(),
        mbx_id: p.mbx_id.clone(),
        status: plane_status(p, state.mailboxes),
        failure: p.failure.clone(),
        layer: p.layer.clone(),
        reserved_mem_mib: p.reserved_mem_mib,
        disk_mib: state.store.mail_disk_mib(&p.project_id).ok(),
        mailboxes: list.ok().flatten().map(count),
        platform_own: own == Some(p.project_id.as_str()),
        backup: project.and_then(|p| {
            mail_backup::view(state, &p, state.backup_board.is_some(), auth::timestamp())
        }),
        upgrade: p.upgrade.as_ref().map(upgrade_status),
        restore_unfinished: (p.restore.as_ref().filter(|_| p.in_restore())).map(|r| {
            RestoreStatus {
                restored_unix: r.restored_at / 1_000_000,
                taken_unix: r.taken_unix,
                failure: r.failure.clone(),
                queue_dropped: r.queue_dropped.clone(),
            }
        }),
        kept_disks: super::mailbox_disks::kept(state, &p.project_id),
    }
}

#[cfg(test)]
pub(super) fn admin_status_for_test(state: &AppState, project: &str) -> AdminPlaneStatus {
    let plane = state.store.mailbox_plane(project).unwrap().unwrap();
    admin_status(state, &plane, None)
}

/// `GET /admin/mail/planes` (operator): every project with mailboxes.
pub(super) async fn admin_list_planes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let planes = state.store.list_mailbox_planes();
    match planes.and_then(|l| Ok((l, platform_own(&state)?))) {
        Ok((l, own)) => {
            let status = |p| admin_status(&state, p, own.as_deref());
            let l: Vec<_> = l.iter().map(status).collect();
            Json(l).into_response()
        }
        Err(e) => internal_error(e),
    }
}

/// `GET /admin/mail/budget` (operator): how much of `--mail-vm-budget-mib` is taken.
pub(super) async fn admin_mail_budget(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> Response {
    if !state.is_admin_request(&headers) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.store.mail_vm_memory() {
        Ok(memory) => Json(MailBudget {
            budget_mib: state.mail_vm_budget_mib,
            per_project_mib: MAIL_VM_SHARE_MIB,
            memory,
        })
        .into_response(),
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
        Ok(Some(p)) => admin_answer(&state, StatusCode::OK, &p),
        Ok(None) => not_enabled(&id),
        Err(e) => internal_error(e),
    }
}

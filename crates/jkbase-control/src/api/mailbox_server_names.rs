//! Readable names for the mail servers (docs/managed-mailboxes-design.md §4.1): setting and showing
//! them, asking DNS where they lead, and which name mail programs are told.
//!
//! **No certificate is asked for before DNS leads here**, and a DNS server that doesn't answer
//! changes nothing. What the store says a name leads to is never taken from here.

use super::mail::{TenantDnsRecord, mail_internal};
use super::mailbox_access::{mail_host, platform};
use super::mailboxes::not_enabled;
use super::*;
use crate::mail::client_setup::MailHosts;
use crate::store::{Leading, NameBar, NameRemoved, NameSet, ServerName};
use jkbase_common::mail_names::{PLATFORM_IMAP, PLATFORM_SMTP, Points};
use jkbase_common::routing::normalize_host;
use std::collections::HashSet;
use std::net::IpAddr;
use std::time::Duration;

/// How often DNS is asked again.
const EVERY: Duration = Duration::from_secs(5 * 60);
/// Names asked about at once.
const AT_ONCE: usize = 8;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/projects/{id}/mail/server-names",
            get(list_names).post(set_name),
        )
        .route(
            "/projects/{id}/mail/server-names/{name}",
            delete(remove_name),
        )
        .route(
            "/projects/{id}/mail/server-names/{name}/check",
            post(check_name),
        )
}

/// What programs are told if they use `l`.
fn hosts(l: &Leading) -> MailHosts {
    match l.platform {
        true => MailHosts {
            smtp: format!("{PLATFORM_SMTP}.{}", l.name.domain),
            ..MailHosts::one(format!("{PLATFORM_IMAP}.{}", l.name.domain))
        },
        false => MailHosts::one(l.name.name()),
    }
}

/// Each name `l` stands for.
fn names(l: &Leading) -> Vec<String> {
    let h = hosts(l);
    match h.imap == h.smtp {
        true => vec![h.imap],
        false => vec![h.imap, h.smtp],
    }
}

/// Whether a program that is told `l` now gets through: DNS leads here, and there is a certificate.
fn works(state: &AppState, l: &Leading) -> bool {
    let Some(certs) = &state.cert_status else {
        return false;
    };
    let loaded = |name: &str| {
        // The platform's own wildcard covers its two, and is there before anything is served.
        l.platform || certs(name) == CertState::Issued
    };
    let here = |n: &String| state.mail_names.points(n) == Points::Here && loaded(n);
    names(l).iter().all(here)
}

/// The servers' names for addresses at `domain`: its readable one if that works now, else the one
/// that always does.
pub(super) fn hosts_for(state: &AppState, mbx_id: &str, domain: &str) -> MailHosts {
    let own = state.store.server_name_of_domain(domain);
    let own = own.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "mail server name not looked up");
        None
    });
    match own.filter(|l| l.plane.mbx_id == mbx_id && works(state, l)) {
        Some(l) => hosts(&l),
        None => MailHosts::one(mail_host(state, mbx_id)),
    }
}

/// The same for the project as a whole, asked by its admin: any name of it does for any address.
pub(super) fn hosts_of_project(state: &AppState, mbx_id: &str) -> anyhow::Result<MailHosts> {
    let all = state.store.mailbox_server_names(mbx_id)?;
    let mut leading = all.into_iter().filter_map(|(_, l)| l.ok());
    Ok(match leading.find(|l| works(state, l)) {
        Some(l) => hosts(&l),
        None => MailHosts::one(mail_host(state, mbx_id)),
    })
}

/// Where `name` leads, against `ours`, a name that is certainly ours. Every address must be: one
/// that isn't gets some of the clients, and may get the certificate's challenge.
async fn points(state: &AppState, name: &str, ours: &str) -> anyhow::Result<Points> {
    let ask = async |name: &str| -> anyhow::Result<(HashSet<IpAddr>, bool)> {
        let v4 = (state.dns_lookup)(name.to_string(), "A");
        let v6 = (state.dns_lookup)(name.to_string(), "AAAA");
        let (v4, v6) = tokio::try_join!(v4, v6)?;
        let all = v4.iter().chain(&v6).map(|a| a.trim().parse());
        Ok((all.collect::<Result<_, _>>()?, !v4.is_empty()))
    };
    let ((theirs, reachable), (own, _)) = tokio::try_join!(ask(name), ask(ours))?;
    anyhow::ensure!(!own.is_empty(), "our own mail name has no address");
    Ok(if !theirs.is_subset(&own) {
        Points::Elsewhere
    } else if !reachable {
        Points::Nowhere
    } else {
        Points::Here
    })
}

/// Ask DNS about a name that leads somewhere, and keep the answer where the proxy looks.
async fn ask(state: &AppState, l: &Leading) {
    let ours = mail_host(state, &l.plane.mbx_id);
    for name in names(l) {
        let name = name.as_str();
        match points(state, name, &ours).await {
            // Programs may be set up with it from here on. On record first; not at all if it
            // leads nowhere by now.
            Ok(Points::Here) => match state.store.note_server_name_used(&l.name.name()) {
                Ok(true) => state.mail_names.note(name, Points::Here),
                Ok(false) => {}
                Err(e) => tracing::warn!(error = %e, name, "mail server name not noted"),
            },
            Ok(other) => state.mail_names.note(name, other),
            Err(e) => tracing::warn!(error = %e, name, "mail server name not checked"),
        }
    }
}

/// Take `name` out of service: no longer ours on HTTPS, and its certificate gone, unless a website
/// has both now.
fn drop_name(state: &AppState, name: &str) {
    if !state.mail_names.remove(name) {
        return;
    }
    let website = state.store.get_domain(name);
    let website = website.map_or(true, |r| {
        r.is_some_and(|r| r.status == DomainStatus::Active)
    });
    if let Some(remove) = state.cert_remove.as_ref().filter(|_| !website) {
        remove(name.to_string());
    }
}

/// Bring the list the proxy goes by into line with the store. Without DNS, so that it can be done
/// before anything is served.
pub fn load_server_names(state: &AppState) -> anyhow::Result<Vec<Leading>> {
    let leading = state.store.leading_server_names()?;
    let mut now: HashSet<String> = leading.iter().flat_map(names).collect();
    // The platform's two stay its own on HTTPS while they are kept for anyone: a project that had
    // such a name before they were reserved is not to get the passwords old programs send there.
    let platform = platform(state);
    if state
        .store
        .server_name_kept(&format!("{PLATFORM_IMAP}.{platform}"))?
    {
        now.extend([PLATFORM_IMAP, PLATFORM_SMTP].map(|l| format!("{l}.{platform}")));
    }
    let gone: Vec<String> = {
        let held = state.mail_names.held();
        let gone = held.keys().filter(|n| !now.contains(*n));
        gone.cloned().collect()
    };
    for n in &gone {
        // Set since the names were read, it stays.
        if state.store.mailbox_server_name(n)?.is_none() {
            drop_name(state, n);
        }
    }
    now.iter().for_each(|n| state.mail_names.add(n));
    Ok(leading)
}

/// One pass over all names.
pub(super) async fn refresh_server_names(state: &Arc<AppState>) {
    let leading = match load_server_names(state) {
        Ok(l) => l,
        Err(e) => return tracing::warn!(error = %e, "mail server names not read"),
    };
    let mut asked = tokio::task::JoinSet::new();
    for l in leading {
        if asked.len() >= AT_ONCE {
            asked.join_next().await;
        }
        let state = state.clone();
        asked.spawn(async move { ask(&state, &l).await });
    }
    while asked.join_next().await.is_some() {}
}

/// Keep asking. The certificates are then the proxy's, at its own pace.
pub async fn server_names_loop(state: Arc<AppState>) {
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        refresh_server_names(&state).await;
    }
}

#[derive(Serialize)]
struct NameStatus {
    /// Programs use it for everything; on the platform's own domain, for all but sending.
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    smtp_name: Option<String>,
    /// `ready`, or what it waits for.
    state: &'static str,
    detail: String,
    /// The DNS record that makes it work.
    #[serde(skip_serializing_if = "Option::is_none")]
    record: Option<TenantDnsRecord>,
}

fn status_of(
    state: &AppState,
    mbx_id: &str,
    name: &ServerName,
    leads: Result<Leading, NameBar>,
) -> NameStatus {
    let ours = mail_host(state, mbx_id);
    let own = name.domain == platform(state);
    let called = name.name();
    let smtp = own.then(|| format!("{PLATFORM_SMTP}.{}", name.domain));
    let (is, detail) = match &leads {
        Err(NameBar::Removed) => (
            "removed",
            "kept for this project, since mail programs may still use it: set it again, or give it \
             up with --release"
                .into(),
        ),
        Err(NameBar::NoMail) => ("mail_off", "the project's mail isn't approved now".into()),
        Err(NameBar::NoDomain) => (
            "domain_gone",
            format!("{} isn't a verified mail domain of this project now", name.domain),
        ),
        Err(NameBar::Website) => (
            "website",
            "a website has this name now; the mail servers answer there no more".into(),
        ),
        Ok(l) => reached(state, l, &ours),
    };
    let record = (!own && is != "removed").then(|| TenantDnsRecord {
        name: called.clone(),
        rtype: "CNAME",
        value: ours,
        purpose: "the mail servers' readable name",
        required: false,
    });
    NameStatus {
        name: called,
        smtp_name: smtp,
        state: is,
        detail,
        record,
    }
}

/// How far a name that leads somewhere has got.
fn reached(state: &AppState, l: &Leading, ours: &str) -> (&'static str, String) {
    let names = names(l);
    let first = |p| names.iter().find(|n| state.mail_names.points(n) == p);
    if let Some(n) = first(Points::Elsewhere) {
        let why = format!(
            "{n} has an address that isn't this platform's: it needs exactly the addresses of \
             {ours}, with no proxy between"
        );
        return ("dns_elsewhere", why);
    }
    if let Some(n) = first(Points::Nowhere) {
        return ("dns_missing", format!("{n} has no address yet"));
    }
    if first(Points::Unasked).is_some() {
        return ("checking", "DNS has not answered yet".into());
    }
    if works(state, l) {
        return ("ready", "mail programs are told this name".into());
    }
    match state.cert_status.as_ref().map(|c| c(&names[0])) {
        Some(CertState::Failed { .. } | CertState::RenewalFailed { .. }) => (
            "certificate_failed",
            "its certificate wasn't issued; it is tried again by itself, or by checking the name"
                .into(),
        ),
        _ => (
            "certificate_pending",
            "its certificate is being issued".into(),
        ),
    }
}

/// The name a row goes by: `smtp.<platform>` is its other half's.
fn row_name(state: &AppState, name: &str) -> String {
    let (name, platform) = (normalize_host(name), platform(state));
    match name == format!("{PLATFORM_SMTP}.{platform}") {
        true => format!("{PLATFORM_IMAP}.{platform}"),
        false => name,
    }
}

/// The plane of the caller's project.
fn plane_of(
    state: &AppState,
    tenant: &Tenant,
    id: &str,
) -> Result<crate::store::MailboxPlane, Box<Response>> {
    if !owns_project(state, tenant, id) {
        return Err(project_not_found(id).into());
    }
    let plane = state.store.mailbox_plane(id);
    let plane = plane.map_err(|e| Box::new(mail_internal(e)))?;
    plane.ok_or_else(|| Box::new(not_enabled(id)))
}

fn no_such_name(name: &str) -> Response {
    let error = format!("'{name}' is not a mail server name of this project");
    (StatusCode::NOT_FOUND, Json(ErrorResponse { error })).into_response()
}

#[derive(Serialize)]
struct Names {
    /// Always works.
    default: String,
    names: Vec<NameStatus>,
}

/// `GET /projects/{id}/mail/server-names`
async fn list_names(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
) -> Response {
    let plane = match plane_of(&state, &tenant, &id) {
        Ok(p) => p,
        Err(e) => return *e,
    };
    match state.store.mailbox_server_names(&plane.mbx_id) {
        Ok(names) => {
            let status = |(n, l)| status_of(&state, &plane.mbx_id, &n, l);
            Json(Names {
                default: mail_host(&state, &plane.mbx_id),
                names: names.into_iter().map(status).collect(),
            })
            .into_response()
        }
        Err(e) => mail_internal(e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetName {
    name: String,
}

/// `POST /projects/{id}/mail/server-names`
async fn set_name(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path(id): Path<String>,
    Json(body): Json<SetName>,
) -> Response {
    if !state.mailboxes {
        return super::mailboxes::not_available();
    }
    if !state.verify_limiter.try_take(&tenant.id) {
        return too_many("too many checks; try again in a few seconds".into());
    }
    let name = normalize_host(body.name.trim());
    let now = auth::timestamp();
    let set = state
        .store
        .set_mailbox_server_name(&id, &tenant.id, &name, now);
    match set {
        Ok(NameSet::Set(n)) => {
            tracing::info!(project = %id, name = %n.name(), "mail server name set");
            checked(&state, &tenant, &id, &n.name()).await
        }
        Ok(NameSet::ProjectGone) => project_not_found(&id),
        Ok(NameSet::NotEnabled) => not_enabled(&id),
        Ok(NameSet::NoDomain) => bad_request(
            "a mail server name is one word in front of a verified mail domain of this project, \
             such as mail.example.com",
        ),
        Ok(NameSet::PlatformOnly) => bad_request(format!(
            "on the platform's own domain the names are {PLATFORM_IMAP}. and {PLATFORM_SMTP}., \
             set together"
        )),
        Ok(NameSet::Website(at)) => conflict(format!(
            "'{at}' is a website's address; choose another name, or remove that domain first"
        )),
        Ok(NameSet::Another(n)) => conflict(format!(
            "the domain has the server name '{n}', which mail programs may use; remove that first"
        )),
        Ok(NameSet::Held) => conflict(format!(
            "mail programs of another project may still send their passwords to '{name}'. Choose \
             another name in front of the domain; or its last project gives it up (`jkbase mail \
             mailboxes server-name rm {name} --release`)"
        )),
        Ok(NameSet::TooMany) => conflict(format!(
            "a project can have used {} names under one domain; give one up first",
            Store::MAX_SERVER_NAMES_PER_DOMAIN
        )),
        Err(e) => mail_internal(e),
    }
}

/// `POST /projects/{id}/mail/server-names/{name}/check`: ask DNS now, and try again for a
/// certificate that failed.
async fn check_name(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, name)): Path<(String, String)>,
) -> Response {
    if !state.verify_limiter.try_take(&tenant.id) {
        return too_many("too many checks; try again in a few seconds".into());
    }
    checked(&state, &tenant, &id, &row_name(&state, &name)).await
}

async fn checked(state: &Arc<AppState>, tenant: &Tenant, id: &str, name: &str) -> Response {
    let plane = match plane_of(state, tenant, id) {
        Ok(p) => p,
        Err(e) => return *e,
    };
    let find = || -> anyhow::Result<_> {
        let names = state.store.mailbox_server_names(&plane.mbx_id)?;
        Ok(names.into_iter().find(|(n, _)| n.name() == name))
    };
    let (row, leads) = match find() {
        Ok(Some(found)) => found,
        Ok(None) => return no_such_name(name),
        Err(e) => return mail_internal(e),
    };
    if let Ok(l) = &leads {
        for n in names(l) {
            state.mail_names.add(&n);
        }
        ask(state, l).await;
        if !l.platform
            && state.mail_names.points(name) == Points::Here
            && !works(state, l)
            && let Some(request) = &state.cert_request
        {
            request(name.to_string());
        }
    }
    Json(status_of(state, &plane.mbx_id, &row, leads)).into_response()
}

#[derive(Deserialize)]
struct Remove {
    #[serde(default)]
    release: bool,
}

#[derive(Serialize)]
struct Removed {
    /// Still tied to this project's mail.
    kept: bool,
}

/// `DELETE /projects/{id}/mail/server-names/{name}?release=true`
async fn remove_name(
    State(state): State<Arc<AppState>>,
    Extension(tenant): Extension<Tenant>,
    Path((id, name)): Path<(String, String)>,
    Query(how): Query<Remove>,
) -> Response {
    let name = row_name(&state, &name);
    let now = auth::timestamp();
    let done = state
        .store
        .remove_mailbox_server_name(&id, &tenant.id, &name, how.release, now);
    let kept = match done {
        Ok(NameRemoved::Kept) => true,
        Ok(NameRemoved::Freed) => false,
        Ok(NameRemoved::ProjectGone) => return project_not_found(&id),
        Ok(NameRemoved::NotFound) => return no_such_name(&name),
        Err(e) => return mail_internal(e),
    };
    tracing::info!(project = %id, name = %name, kept, "mail server name removed");
    if let Err(e) = load_server_names(&state) {
        tracing::warn!(error = %e, "mail server names not read");
    }
    Json(Removed { kept }).into_response()
}

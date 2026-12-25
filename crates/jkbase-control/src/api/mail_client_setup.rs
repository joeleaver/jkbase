//! Mail programs that set themselves up (docs/managed-mailboxes-design.md §8.6): the SRV records of
//! a customer's domain, and what Thunderbird, Outlook and Apple's devices are answered. There only
//! while mailboxes are switched on ([`super::router`]).
//!
//! Anyone may ask, without a password. So the answer is **the domain's**: the same whether or not
//! the address is a mailbox, which isn't looked up, and only for a domain whose own public DNS
//! already leads to jkbase ([`Store::mail_setup_plane`]). It is written from the host's tables; no
//! VM is asked or woken. No address is in a log.

use super::mail::{RecordCheck, TenantDnsRecord};
use super::mailbox_access::{mail_host, platform};
use super::mailbox_setup::{guarded, too_often};
use super::*;
use crate::mail::client_setup::{
    PORTS, apple_profile, autoconfig, autodiscover, autodiscover_address,
};
use crate::store::MailDomain;
use axum::Form;
use axum::body::Bytes;
use axum::http::header;
use jkbase_common::mail_address::canonical_address;
use jkbase_common::routing::normalize_host;
use std::time::Instant;

/// Well over what Outlook sends.
const MAX_QUESTION: usize = 8 * 1024;

/// The proxy sends `autoconfig.` and `autodiscover.<platform>` to the first two (`mail_setup.rs`
/// in jkbase-proxy); the others are the setup page's.
pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/mail/config-v1.1.xml", get(thunderbird))
        .route("/mail/autodiscover.xml", post(outlook))
        .route("/mail/profile", post(apple))
        .route("/mail/profile.js", get(script))
        .layer(DefaultBodyLimit::max(MAX_QUESTION))
}

/// Whose settings are asked for.
struct Found {
    address: String,
    host: String,
}

/// The settings for `address`, or the one answer to all that have none.
fn find(state: &AppState, address: Option<&str>) -> Result<Found, Box<Response>> {
    let none = || Box::new(StatusCode::NOT_FOUND.into_response());
    // No mailbox has any but ASCII.
    let address = address.and_then(canonical_address).filter(|a| a.is_ascii());
    let address = address.ok_or_else(none)?;
    let plane = state.store.mail_setup_plane(&address);
    let plane = plane.map_err(|e| Box::new(super::mail::mail_internal(e)))?;
    let host = mail_host(state, &plane.ok_or_else(none)?);
    Ok(Found { address, host })
}

fn document(kind: &'static str, body: String) -> Response {
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CACHE_CONTROL, "no-store"),
    ];
    (headers, body).into_response()
}

#[derive(Deserialize)]
struct Asked {
    emailaddress: Option<String>,
}

/// `GET /mail/config-v1.1.xml?emailaddress=…`
async fn thunderbird(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(asked): Query<Asked>,
) -> Response {
    if !state.setup_limits.asks(&headers, Instant::now()) {
        return too_often();
    }
    match find(&state, asked.emailaddress.as_deref()) {
        Ok(f) => {
            let domain = f.address.rsplit_once('@').map_or("", |(_, d)| d);
            document("application/xml", autoconfig(domain, &f.host))
        }
        Err(e) => *e,
    }
}

/// `POST /mail/autodiscover.xml`
async fn outlook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    question: Bytes,
) -> Response {
    if !state.setup_limits.asks(&headers, Instant::now()) {
        return too_often();
    }
    let Some(address) = autodiscover_address(&question) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match find(&state, Some(&address)) {
        Ok(f) => document("application/xml", autodiscover(&f.address, &f.host)),
        Err(e) => *e,
    }
}

#[derive(Deserialize)]
struct ProfileFor {
    address: String,
}

/// `POST /mail/profile`, from the setup page: the address isn't in the URL.
async fn apple(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(b): Form<ProfileFor>,
) -> Response {
    if !state.setup_limits.asks(&headers, Instant::now()) {
        return too_often();
    }
    match find(&state, Some(&b.address)) {
        Ok(f) => {
            let profile = apple_profile(&platform(&state), &f.address, &f.host);
            let name = [(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"mailbox.mobileconfig\"",
            )];
            (name, document("application/x-apple-aspen-config", profile)).into_response()
        }
        Err(e) => *e,
    }
}

async fn script() -> Response {
    guarded(
        "text/javascript; charset=utf-8",
        include_str!("setup_page/profile.js"),
    )
}

/// The records by which mail programs find `md`'s servers: none unless its project has mailboxes.
pub(super) fn srv_records(
    state: &AppState,
    md: &MailDomain,
) -> anyhow::Result<Vec<TenantDnsRecord>> {
    if !state.mailboxes {
        return Ok(Vec::new());
    }
    let plane = state.store.mailbox_plane(&md.project_id)?;
    let Some(plane) = plane.filter(|p| p.state.keeps_names()) else {
        return Ok(Vec::new());
    };
    let host = mail_host(state, &plane.mbx_id);
    let record = |service: &str, port: u16, host: &str, purpose| TenantDnsRecord {
        name: format!("_{service}._tcp.{}", md.domain),
        rtype: "SRV",
        value: format!("0 1 {port} {host}"),
        purpose,
        required: false,
    };
    const PROGRAMS: &str = "mail programs set themselves up";
    let mut out = vec![
        record("imaps", PORTS.imaps, &host, PROGRAMS),
        record("submissions", PORTS.submissions, &host, PROGRAMS),
        record("caldavs", PORTS.https, &host, PROGRAMS),
        record("carddavs", PORTS.https, &host, PROGRAMS),
    ];
    // On the platform's own domain Outlook asks there anyway.
    let platform = platform(state);
    if md.domain != platform {
        let host = format!("autodiscover.{platform}");
        out.push(record("autodiscover", PORTS.https, &host, "Outlook"));
    }
    Ok(out)
}

/// Whether an SRV answer names the port and host of `want`, at whatever priority and weight.
fn same_server(answer: &str, want: &str) -> bool {
    let server = |s: &str| {
        let fields: Vec<&str> = s.split_whitespace().collect();
        let [priority, weight, port, host] = fields[..] else {
            return None;
        };
        priority.parse::<u16>().ok()?;
        weight.parse::<u16>().ok()?;
        Some((port.parse::<u16>().ok()?, normalize_host(host)))
    };
    server(answer).is_some_and(|a| Some(a) == server(want))
}

/// Look `records` up in public DNS, all at once. Only names under the customer's own domain are
/// asked for, and nothing an answer names is looked up or connected to.
pub(super) async fn check_srv(state: &AppState, records: Vec<TenantDnsRecord>) -> Vec<RecordCheck> {
    let ask = |r: &TenantDnsRecord| tokio::spawn((state.dns_lookup)(r.name.clone(), "SRV"));
    let asked: Vec<_> = records.iter().map(ask).collect();
    let mut out = Vec::with_capacity(records.len());
    for (r, answer) in records.into_iter().zip(asked) {
        let result = match answer.await.map_err(anyhow::Error::from).flatten() {
            Ok(answers) if answers.iter().any(|a| same_server(a, &r.value)) => "ok",
            Ok(_) => "missing",
            Err(e) => {
                tracing::warn!(error = %e, name = %r.name, "mail verify DNS lookup failed");
                "lookup_failed"
            }
        };
        out.push(RecordCheck {
            name: r.name,
            rtype: r.rtype,
            expected: r.value,
            result,
        });
    }
    out
}

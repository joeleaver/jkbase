//! The recipient's pages on `mail.{domain}` (design §4(l)), served on the edge's loopback listener
//! beside `/v1/send`:
//! - `GET /u/{token}` shows two buttons; `POST /u/{token}` unsubscribes (RFC 8058 one-click posts
//!   `List-Unsubscribe=One-Click` here; the page's "all" button adds `scope=all`). A GET never
//!   changes anything, since link scanners prefetch them.
//! - `POST /u/{token}/undo` spends the Undo nonce the unsubscribe answer carried.
//! - `GET /r/{project}` is the re-subscribe form with its proof of work ([`super::pow`]);
//!   `POST /r/{project}` hands the request to the server through a queue and always answers the
//!   same page, whatever the server will decide.
//! - `GET /c/{token}` shows a confirmation's boxes; `POST /c/{token}` lifts the ticked ones.
//!
//! Every answer carries a strict CSP, `Referrer-Policy: no-referrer` (the URL holds a token) and
//! `Cache-Control: no-store`. Nothing a form posts is logged (P0-MAIL-10).

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use jkbase_common::mail_marketing::*;
use tokio::sync::mpsc;

use super::MarketingClient;
use super::html::{CSP, POW_JS, esc, page};
use super::pow::{PowGate, trim_address};
use crate::api::{ClientId, Pool, PoolLimits};
use crate::policy::PolicyError;

/// Largest form body: two short fields and a challenge, or a handful of boxes.
const MAX_FORM: usize = 4096;
/// A form body must arrive within this (a one-click body is ~26 bytes). It is read before the
/// request takes a page slot, so a trickled body never holds a slot of the page pools; it does
/// hold a connection of the edge's shared [`crate::api::MAX_CONNECTIONS`], so reads are counted
/// per source ([`FORM_POOL`]) and one source can't hold most connections with trickled forms.
const FORM_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Re-subscribe requests waiting to reach the server.
pub const RESUB_QUEUE: usize = 4096;
/// Page requests in progress from one source address (IPv6 by /64).
pub const PAGE_SOURCE_REQUESTS: usize = 16;
/// Pools are per page family: the unsubscribe pages (RFC 8058 one-click, Undo) have their own, so
/// load on the re-subscribe and confirmation pages can never keep a recipient from leaving.
const PAGE_POOL: PoolLimits = PoolLimits {
    total_bytes: 0,
    total_requests: 1024,
    client_bytes: 0,
    client_requests: PAGE_SOURCE_REQUESTS,
    process_bytes: 0,
    client_process_bytes: 0,
};
/// Form bodies being read, before the family's page pool is asked: [`PAGE_SOURCE_REQUESTS`] per
/// source and 1024 in all, per page family like the page pools, so trickled re-subscribe or
/// confirmation forms can't fill the reads one-click unsubscribes need. A trickled body holds its
/// connection for up to [`FORM_READ_TIMEOUT`] at the client's pace, so these are the page
/// connections a client controls; the page pools' slots are held only for the server's answer.
const FORM_POOL: PoolLimits = PAGE_POOL;
/// Longest address the form takes (RFC 5321's path limit).
const MAX_ADDRESS: usize = 254;

pub struct PagesState {
    pub client: Arc<dyn MarketingClient>,
    pub pow: PowGate,
    resub: mpsc::Sender<ResubRequest>,
    /// `/u…`: unsubscribe and Undo.
    unsub_pool: Arc<Pool>,
    /// `/r…` and `/c…`: re-subscribe and confirmation.
    pool: Arc<Pool>,
    /// Unsubscribe form bodies being read, per source ([`FORM_POOL`]).
    unsub_forms: Arc<Pool>,
    /// Re-subscribe and confirmation form bodies being read, per source ([`FORM_POOL`]).
    forms: Arc<Pool>,
    now: fn() -> u64,
}

impl PagesState {
    /// The pages' state and the queue's receiving end, for [`forward_resubscribes`].
    pub fn new(client: Arc<dyn MarketingClient>) -> (Arc<Self>, mpsc::Receiver<ResubRequest>) {
        Self::with(client, PowGate::new(), crate::now_unix)
    }

    /// [`Self::new`] with a chosen proof-of-work gate and clock (tests).
    pub fn with(
        client: Arc<dyn MarketingClient>,
        pow: PowGate,
        now: fn() -> u64,
    ) -> (Arc<Self>, mpsc::Receiver<ResubRequest>) {
        let (tx, rx) = mpsc::channel(RESUB_QUEUE);
        let st = Arc::new(Self {
            client,
            pow,
            resub: tx,
            unsub_pool: Pool::new(PAGE_POOL),
            pool: Pool::new(PAGE_POOL),
            unsub_forms: Pool::new(FORM_POOL),
            forms: Pool::new(FORM_POOL),
            now,
        });
        (st, rx)
    }
}

pub fn router(st: Arc<PagesState>) -> Router {
    Router::new()
        .route("/u/{token}", get(unsub_page).post(unsub_post))
        .route("/u/{token}/undo", axum::routing::post(undo_post))
        .route("/r/{project}", get(resub_page).post(resub_post))
        .route("/c/{token}", get(confirm_page).post(confirm_post))
        .route("/pow.js", get(pow_js))
        .with_state(st)
}

/// Hand queued re-subscribe requests to the server, retrying a busy one a few times. Runs until
/// the pages (every sender) are gone.
pub async fn forward_resubscribes(
    client: Arc<dyn MarketingClient>,
    mut rx: mpsc::Receiver<ResubRequest>,
) {
    while let Some(req) = rx.recv().await {
        let mut delay = Duration::from_millis(500);
        for attempt in 1..=5 {
            match client.resubscribe_request(&req).await {
                Ok(()) | Err(PolicyError::Final(_)) => break,
                Err(e) if attempt == 5 => {
                    tracing::error!(error = %e, "re-subscribe request lost after retries");
                }
                Err(_) => {
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
            }
        }
    }
}

fn html(status: StatusCode, body: String) -> Response {
    let mut r = (status, body).into_response();
    let h = r.headers_mut();
    let set = |h: &mut axum::http::HeaderMap, k, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(h, header::CONTENT_TYPE, "text/html; charset=utf-8");
    set(h, header::CONTENT_SECURITY_POLICY, CSP);
    set(h, header::REFERRER_POLICY, "no-referrer");
    set(h, header::CACHE_CONTROL, "no-store");
    set(h, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(h, header::X_FRAME_OPTIONS, "DENY");
    r
}

fn invalid_link() -> Response {
    html(
        StatusCode::NOT_FOUND,
        page(
            "This link isn't valid",
            "<p>It may have been copied incompletely, or it has expired.</p>",
            false,
        ),
    )
}

fn unavailable() -> Response {
    html(
        StatusCode::SERVICE_UNAVAILABLE,
        page(
            "Please try again",
            "<p>This page is briefly unavailable. Nothing was changed.</p>",
            false,
        ),
    )
}

fn busy() -> Response {
    html(
        StatusCode::TOO_MANY_REQUESTS,
        page(
            "Please try again",
            "<p>Too many requests at once.</p>",
            false,
        ),
    )
}

/// Parse `application/x-www-form-urlencoded`: pairs in order, `+` as space, `%XX` decoded. A pair
/// that doesn't decode to UTF-8 is skipped.
pub(crate) fn form_pairs(body: &[u8]) -> Vec<(String, String)> {
    fn dec(s: &[u8]) -> Option<String> {
        let mut out = Vec::with_capacity(s.len());
        let mut i = 0;
        while i < s.len() {
            match s[i] {
                b'+' => out.push(b' '),
                b'%' if i + 2 < s.len() => {
                    let h = &s[i + 1..i + 3];
                    if !h.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    out.push(u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()?);
                    i += 2;
                }
                b'%' => return None,
                b => out.push(b),
            }
            i += 1;
        }
        String::from_utf8(out).ok()
    }
    body.split(|b| *b == b'&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let (k, v) = match p.iter().position(|b| *b == b'=') {
                Some(i) => (&p[..i], &p[i + 1..]),
                None => (p, &b""[..]),
            };
            Some((dec(k)?, dec(v)?))
        })
        .collect()
}

fn field<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// The form body, if `id` isn't already reading its share of `forms` (the page family's form-read
/// pool) and it arrives in time and
/// fits (`None` = answer [`busy`]; a source at its share is answered with the body unread). A
/// body that isn't urlencoded (RFC 8058 allows a one-click POST as `multipart/form-data`) reads
/// as no fields.
async fn form(forms: &Arc<Pool>, id: &ClientId, req: Request) -> Option<Vec<(String, String)>> {
    let _reading = forms.enter(id.clone()).ok()?;
    let urlencoded = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';').next().is_some_and(|t| {
                t.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            })
        });
    let body: Body = req.into_body();
    let bytes = tokio::time::timeout(FORM_READ_TIMEOUT, to_bytes(body, MAX_FORM))
        .await
        .ok()?
        .ok()?;
    Some(if urlencoded {
        form_pairs(&bytes)
    } else {
        vec![]
    })
}

/// A page-request slot in `pool` for the caller's address; `None` = answer [`busy`].
fn slot(pool: &Arc<Pool>, id: &ClientId) -> Option<crate::api::admission::Ticket> {
    pool.enter(id.clone()).ok()
}

fn list_label(list: &str) -> String {
    format!("the &ldquo;{}&rdquo; list", esc(list))
}

async fn unsub_page(
    State(st): State<Arc<PagesState>>,
    Path(token): Path<String>,
    req: Request,
) -> Response {
    let Some(_slot) = slot(&st.unsub_pool, &ClientId::from_headers(req.headers())) else {
        return busy();
    };
    if !plausible_unsub_token(&token) {
        return invalid_link();
    }
    match st.client.lookup(&token).await {
        Ok(LookupResponse::Found {
            list,
            sender_domain,
        }) => {
            let t = esc(&token);
            let body = format!(
                "<p>Choose what to stop receiving from <b>{d}</b>.</p>\
<form method=\"post\" action=\"/u/{t}\"><button type=\"submit\">Unsubscribe from {l}</button></form>\
<form method=\"post\" action=\"/u/{t}\"><input type=\"hidden\" name=\"scope\" value=\"all\">\
<button type=\"submit\">Unsubscribe from all of {d}&rsquo;s marketing mail</button></form>\
<p class=\"small\">Mail you asked for, such as receipts and password resets, still arrives.</p>",
                d = esc(&sender_domain),
                l = list_label(&list),
            );
            html(StatusCode::OK, page("Unsubscribe", &body, false))
        }
        Ok(LookupResponse::Unknown) => invalid_link(),
        Err(_) => unavailable(),
    }
}

async fn unsub_post(
    State(st): State<Arc<PagesState>>,
    Path(token): Path<String>,
    req: Request,
) -> Response {
    let id = ClientId::from_headers(req.headers());
    let Some(pairs) = form(&st.unsub_forms, &id, req).await else {
        return busy();
    };
    let Some(_slot) = slot(&st.unsub_pool, &id) else {
        return busy();
    };
    if !plausible_unsub_token(&token) {
        return invalid_link();
    }
    let all = field(&pairs, "scope") == Some("all");
    let ureq = UnsubRequest {
        token: token.clone(),
        all,
        via: UnsubVia::Https,
    };
    match st.client.unsubscribe(&ureq).await {
        Ok(UnsubResponse::Done {
            changed,
            undo,
            list,
            sender_domain,
        }) => {
            let what = if all {
                format!(
                    "all of <b>{}</b>&rsquo;s marketing mail",
                    esc(&sender_domain)
                )
            } else {
                format!("{} from <b>{}</b>", list_label(&list), esc(&sender_domain))
            };
            let mut body = if changed {
                format!("<p>You won&rsquo;t get {what} any more.</p>")
            } else {
                format!("<p>You were already unsubscribed from {what}.</p>")
            };
            if let Some(nonce) = undo {
                body.push_str(&format!(
                    "<form method=\"post\" action=\"/u/{t}/undo\"><input type=\"hidden\" \
name=\"nonce\" value=\"{n}\"><button type=\"submit\">Undo</button></form>\
<p class=\"small\">Clicked by mistake? Undo works once, for the next 10 minutes.</p>",
                    t = esc(&token),
                    n = esc(&nonce),
                ));
            }
            html(StatusCode::OK, page("Unsubscribed", &body, false))
        }
        Ok(UnsubResponse::Unknown) => invalid_link(),
        Err(_) => unavailable(),
    }
}

async fn undo_post(
    State(st): State<Arc<PagesState>>,
    Path(token): Path<String>,
    req: Request,
) -> Response {
    let id = ClientId::from_headers(req.headers());
    let Some(pairs) = form(&st.unsub_forms, &id, req).await else {
        return busy();
    };
    let Some(_slot) = slot(&st.unsub_pool, &id) else {
        return busy();
    };
    let nonce = field(&pairs, "nonce").unwrap_or_default();
    if !plausible_unsub_token(&token) || nonce.is_empty() || nonce.len() > 64 {
        return invalid_link();
    }
    match st.client.undo(&token, nonce).await {
        Ok(UndoResponse { undone: true }) => html(
            StatusCode::OK,
            page(
                "Undone",
                "<p>Your unsubscribe was undone; you&rsquo;re subscribed as before.</p>",
                false,
            ),
        ),
        Ok(UndoResponse { undone: false }) => html(
            StatusCode::OK,
            page(
                "Can't undo",
                "<p>This Undo has expired or was already used, or a newer unsubscribe replaced \
it. Nothing was changed.</p>",
                false,
            ),
        ),
        Err(_) => unavailable(),
    }
}

/// A project id as the page takes it: a DNS label.
fn plausible_project(p: &str) -> bool {
    (1..=63).contains(&p.len())
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn source_key(req: &Request) -> String {
    ClientId::from_headers(req.headers()).to_string()
}

fn resub_form(st: &PagesState, project: &str, source: &str, note: &str) -> String {
    let ch = st.pow.issue(project, source, (st.now)());
    format!(
        "{note}<p>If you unsubscribed from this sender&rsquo;s mail and want it again, enter your \
address. If it can be re-subscribed, we&rsquo;ll email you a link to choose what to receive.</p>\
<form id=\"resub\" method=\"post\" action=\"/r/{p}\">\
<label>Email address <input type=\"email\" name=\"address\" required maxlength=\"{MAX_ADDRESS}\" \
autocomplete=\"email\"></label><input type=\"hidden\" name=\"challenge\" value=\"{c}\">\
<input type=\"hidden\" name=\"counter\" value=\"\"><button type=\"submit\">Continue</button>\
<p id=\"status\" class=\"small\"></p></form>\
<noscript><p>This form needs JavaScript for a short browser check.</p></noscript>",
        p = esc(project),
        c = esc(&ch),
    )
}

async fn resub_page(
    State(st): State<Arc<PagesState>>,
    Path(project): Path<String>,
    req: Request,
) -> Response {
    let Some(_slot) = slot(&st.pool, &ClientId::from_headers(req.headers())) else {
        return busy();
    };
    if !plausible_project(&project) {
        return invalid_link();
    }
    let body = resub_form(&st, &project, &source_key(&req), "");
    html(StatusCode::OK, page("Get this mail again", &body, true))
}

/// The one answer a solved form gets, whatever happens next (§4(l): no oracle).
pub(crate) const RESUB_DONE: &str = "<p>Thanks. If this address can be re-subscribed, a \
confirmation email will arrive within 7 days, though it may take longer. Open the link in it to \
choose what to receive.</p><p class=\"small\">If nothing arrives, this address may not be one \
this sender can re-subscribe.</p>";

async fn resub_post(
    State(st): State<Arc<PagesState>>,
    Path(project): Path<String>,
    req: Request,
) -> Response {
    if !plausible_project(&project) {
        return invalid_link();
    }
    let id = ClientId::from_headers(req.headers());
    let source = source_key(&req);
    let Some(pairs) = form(&st.forms, &id, req).await else {
        return busy();
    };
    let Some(_slot) = slot(&st.pool, &id) else {
        return busy();
    };
    let address = trim_address(field(&pairs, "address").unwrap_or_default());
    let challenge = field(&pairs, "challenge").unwrap_or_default();
    let counter = field(&pairs, "counter").unwrap_or_default();
    if let Err(e) = st
        .pow
        .verify(challenge, &project, address, counter, (st.now)())
    {
        tracing::info!(reason = %e, "re-subscribe form check failed");
        let note = "<p><b>The browser check didn&rsquo;t complete. Please try again.</b></p>";
        let body = resub_form(&st, &project, &source, note);
        return html(
            StatusCode::BAD_REQUEST,
            page("Get this mail again", &body, true),
        );
    }
    // Only a shape check here; whether the address qualifies is the server's, later. Either way
    // the answer below is the same page.
    let shaped = address.len() <= MAX_ADDRESS
        && address.contains('@')
        && !address.chars().any(char::is_control);
    if shaped {
        let r = ResubRequest {
            project_id: project,
            address: address.to_string(),
        };
        // Never wait for room while holding a slot: a full queue is load, answered as such.
        match st.resub.try_send(r) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => return busy(),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::error!("re-subscribe queue closed");
            }
        }
    }
    html(StatusCode::OK, page("Check your email", RESUB_DONE, false))
}

fn scope_value(s: &Scope) -> String {
    match s {
        Scope::All => "all".into(),
        Scope::List(l) => format!("list:{l}"),
    }
}

fn scope_label(o: &ScopeOption, sender: &str) -> String {
    match &o.scope {
        Scope::All => format!("All of <b>{}</b>&rsquo;s marketing mail", esc(sender)),
        Scope::List(l) if o.exception => {
            format!("Only {} (an exception to &ldquo;all&rdquo;)", list_label(l))
        }
        Scope::List(l) => {
            let mut s = list_label(l);
            if let Some(c) = s.get_mut(0..1) {
                c.make_ascii_uppercase();
            }
            s
        }
    }
}

async fn confirm_page(
    State(st): State<Arc<PagesState>>,
    Path(token): Path<String>,
    req: Request,
) -> Response {
    let Some(_slot) = slot(&st.pool, &ClientId::from_headers(req.headers())) else {
        return busy();
    };
    if !plausible_confirm_token(&token) {
        return invalid_link();
    }
    match st.client.confirm_view(&token).await {
        Ok(ConfirmView::Valid {
            sender_domain,
            options,
        }) => {
            let mut boxes = String::new();
            for o in &options {
                boxes.push_str(&format!(
                    "<label><input type=\"checkbox\" name=\"lift\" value=\"{v}\"> {l}</label>",
                    v = esc(&scope_value(&o.scope)),
                    l = scope_label(o, &sender_domain),
                ));
            }
            let body = format!(
                "<p>Tick what you want to receive from <b>{d}</b> again.</p>\
<form method=\"post\" action=\"/c/{t}\">{boxes}<button type=\"submit\">Save</button></form>\
<p class=\"small\">Nothing changes unless you save. This link works once.</p>",
                d = esc(&sender_domain),
                t = esc(&token),
            );
            html(StatusCode::OK, page("Get this mail again", &body, false))
        }
        Ok(ConfirmView::Invalid) => invalid_link(),
        Err(_) => unavailable(),
    }
}

async fn confirm_post(
    State(st): State<Arc<PagesState>>,
    Path(token): Path<String>,
    req: Request,
) -> Response {
    let id = ClientId::from_headers(req.headers());
    let Some(pairs) = form(&st.forms, &id, req).await else {
        return busy();
    };
    let Some(_slot) = slot(&st.pool, &id) else {
        return busy();
    };
    if !plausible_confirm_token(&token) {
        return invalid_link();
    }
    let mut lift: Vec<Scope> = pairs
        .iter()
        .filter(|(k, _)| k == "lift")
        .filter_map(|(_, v)| match v.as_str() {
            "all" => Some(Scope::All),
            v => v
                .strip_prefix("list:")
                .filter(|l| valid_list(l))
                .map(|l| Scope::List(l.to_string())),
        })
        .collect();
    lift.sort();
    lift.dedup();
    let ticked = !lift.is_empty();
    let areq = ConfirmApplyRequest {
        token: token.clone(),
        lift,
    };
    match st.client.confirm_apply(&areq).await {
        Ok(ConfirmApplied::Applied { .. }) if !ticked => html(
            StatusCode::OK,
            page(
                "Nothing changed",
                "<p>You didn&rsquo;t tick anything, so you stay unsubscribed.</p>",
                false,
            ),
        ),
        Ok(ConfirmApplied::Applied { .. }) => html(
            StatusCode::OK,
            page(
                "You're subscribed again",
                "<p>You&rsquo;ll get the mail you ticked again.</p>",
                false,
            ),
        ),
        Ok(ConfirmApplied::Invalid) => invalid_link(),
        Err(_) => unavailable(),
    }
}

async fn pow_js() -> Response {
    let mut r = POW_JS.into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/javascript; charset=utf-8"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("max-age=3600"),
    );
    r
}

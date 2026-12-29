//! A visit to a tenant's app: which VM it goes to, and what becomes of it when that VM ends under it.
//!
//! It goes to another VM only if that can't do anything twice. While no connection was made, any visit
//! does, for [`NEXT_VM_WAIT`] at most. After one was made, only a GET or HEAD without a body that has no
//! answer yet, and once.

use crate::body::{ProxyBody, full_body};
use crate::forward::{bad_gateway, forward_request, not_found, payment_required};
use crate::headers::ClientInfo;
use crate::vm_ends::Life;
use crate::{SharedState, WakeError};
use http_body_util::BodyExt;
use hyper::body::{Body, Incoming};
use hyper::upgrade::OnUpgrade;
use hyper::{Method, Request, Response, StatusCode, http};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};
use tracing::{error, info};

/// How long a visit that reaches no VM looks for the next. As long as one may queue for a wake.
const NEXT_VM_WAIT: Duration = Duration::from_secs(30);

/// The app a request is for, and who sent it.
pub(crate) struct App<'a> {
    pub(crate) project_id: &'a str,
    pub(crate) host_key: &'a str,
    pub(crate) site: Option<&'a str>,
    pub(crate) client: ClientInfo,
}

/// A VM a visit was given, and that VM's life.
pub(crate) struct Backend {
    pub(crate) ip: String,
    pub(crate) life: Life,
}

/// Why there is no answer from a VM.
pub(crate) enum Failed {
    /// No connection was made, as the VM ended first or the next isn't up yet.
    Unreached(anyhow::Error),
    /// The VM ended after a connection was made.
    Stopped,
    Other(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Failed {
    fn from(e: E) -> Self {
        Failed::Other(e.into())
    }
}

/// A request on its way to a VM.
pub(crate) struct Outgoing {
    pub(crate) head: http::request::Parts,
    /// The client's side of an upgrade it asks for.
    pub(crate) client_upgrade: Option<OnUpgrade>,
    body: Option<Incoming>,
    /// Sent twice, it does what it does once.
    harmless: bool,
}

impl Outgoing {
    pub(crate) fn new(mut req: Request<Incoming>) -> Self {
        // Before the body is taken from it.
        let upgrade = jkbase_wsproxy::is_upgrade_request(req.headers());
        let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));
        let (head, body) = req.into_parts();
        let safe = matches!(head.method, Method::GET | Method::HEAD);
        Outgoing {
            harmless: safe && body.is_end_stream(),
            head,
            client_upgrade,
            body: Some(body),
        }
    }

    /// The body, to be sent now. Only a `harmless` request is sent twice, and it has none.
    pub(crate) fn send_body(&mut self) -> ProxyBody {
        match self.body.take() {
            Some(body) => body.map_err(std::io::Error::other).boxed(),
            None => full_body(""),
        }
    }
}

/// The app's VM, if one is routed. Activity is recorded per project (the VM), not per host, and before
/// the table is unlocked: a hibernation has to lock it to take the route away, so whoever finds a route
/// has stamped it before the VM goes to sleep. The VM's life is taken under that lock too: a VM ends
/// after its route is gone, or keeps it for its successor.
pub(crate) async fn routed(shared: &SharedState, app: &App<'_>) -> Option<Backend> {
    let table = shared.routes.read().await;
    let ip = table.get(app.host_key).cloned()?;
    shared.record_activity(app.project_id).await;
    let life = shared.vm_ends.life(app.project_id);
    Some(Backend { ip, life })
}

/// The app's VM, woken. `Err`: the answer when it can't be.
pub(crate) async fn woken(
    shared: &SharedState,
    app: &App<'_>,
) -> Result<Backend, Response<ProxyBody>> {
    let project_id = app.project_id;
    let Some(ref cb) = shared.wake_cb else {
        return Err(not_found(app.host_key));
    };
    info!(project = %project_id, host = %app.host_key, "waking hibernated project");
    let starting = || {
        Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header("Content-Type", "text/plain")
            .header("Retry-After", "5")
            .body(full_body("project is starting up, please retry"))
            .unwrap()
    };
    match (cb)(project_id.to_string()).await {
        Ok(ip) => {
            // Its route and life in one look, as it may have ended since. One without a route (any more)
            // is tried where it was.
            if let Some(backend) = routed(shared, app).await {
                return Ok(backend);
            }
            shared.record_activity(project_id).await;
            let life = shared.vm_ends.life(project_id);
            Ok(Backend { ip, life })
        }
        Err(WakeError::OverQuota(reason)) => {
            info!(project = %project_id, %reason, "refusing wake: over quota");
            Err(payment_required(&reason))
        }
        Err(WakeError::Unavailable(e)) => {
            error!(project = %project_id, error = %e, "failed to wake project");
            Err(starting())
        }
        Err(WakeError::RateLimited(reason)) => {
            // Throttled (per-project backoff / plane rate cap) — same client-facing shape as a
            // transient failure: retry shortly.
            info!(project = %project_id, %reason, "refusing wake: rate limited");
            Err(starting())
        }
        Err(WakeError::Gone(reason)) => {
            // No deployable content — don't pretend it's "starting up" (it never will
            // be) and don't send a short Retry-After that makes clients hammer.
            info!(project = %project_id, %reason, "refusing wake: project has no deployment");
            Err(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("Content-Type", "text/plain")
                .body(full_body(
                    "This project has no active deployment. Redeploy it to bring it back online.",
                ))
                .unwrap())
        }
    }
}

/// The answer to a visit, and whether it is `backend`'s own: not a later VM's, nor the proxy's.
pub(crate) async fn answer(
    shared: &SharedState,
    app: &App<'_>,
    mut backend: Backend,
    req: Request<Incoming>,
) -> (Response<ProxyBody>, bool) {
    let project_id = app.project_id;
    let mut out = Outgoing::new(req);
    let (mut first, mut moved) = (true, false);
    let mut give_up: Option<Instant> = None;
    loop {
        match forward_request(shared, &backend, app, &mut out).await {
            Ok(resp) => return (resp, first),
            Err(Failed::Other(e)) => {
                error!(project = %project_id, error = %e, "backend request failed");
                return (bad_gateway(), false);
            }
            Err(Failed::Unreached(e)) => {
                let until = *give_up.get_or_insert_with(|| Instant::now() + NEXT_VM_WAIT);
                let next = timeout_at(until, backend.life.gap_over()).await;
                if next.is_err() || Instant::now() >= until {
                    error!(project = %project_id, error = %e, "no next VM in time");
                    return (bad_gateway(), false);
                }
            }
            // Once: an app that sleeps while it still owes an answer must not be woken over and over.
            Err(Failed::Stopped) if !moved && out.harmless => {
                info!(project = %project_id, "the VM was stopped before it answered; asking the next");
                (moved, give_up) = (true, None);
            }
            Err(Failed::Stopped) => {
                info!(project = %project_id, "the VM was stopped before it answered");
                return (stopped(), false);
            }
        }
        first = false;
        backend = match routed(shared, app).await {
            Some(next) => next,
            None => match woken(shared, app).await {
                Ok(next) => next,
                Err(refusal) => return (refusal, false),
            },
        };
    }
}

/// 502 for a request whose VM ended before it answered, and which may have had its effect.
fn stopped() -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .header("Content-Type", "text/plain")
        .body(full_body(
            "the app was stopped before it answered; the request may or may not have been carried out",
        ))
        .unwrap()
}

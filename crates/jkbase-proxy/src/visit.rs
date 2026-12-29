//! A visit to a tenant's app: which VM it goes to, and what becomes of it when that VM ends under it.
//!
//! It is given to another VM once at most, and only if that can't do anything twice: nothing of it was
//! sent yet, or it is a GET or HEAD without a body and no answer has begun.

use crate::body::{ProxyBody, full_body};
use crate::forward::{bad_gateway, forward_request, not_found, payment_required};
use crate::headers::ClientInfo;
use crate::vm_ends::Life;
use crate::{SharedState, WakeError};
use http_body_util::BodyExt;
use hyper::body::{Body, Incoming};
use hyper::upgrade::OnUpgrade;
use hyper::{Method, Request, Response, StatusCode, http};
use tracing::{error, info};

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
    /// The VM ended first.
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

    /// The body, to be sent now. Only a request that [`Self::may_go_again`] is sent twice, and it has none.
    pub(crate) fn send_body(&mut self) -> ProxyBody {
        match self.body.take() {
            Some(body) => body.map_err(std::io::Error::other).boxed(),
            None => full_body(""),
        }
    }

    fn may_go_again(&self) -> bool {
        self.body.is_some() || self.harmless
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

/// The answer of `backend`, or of the VM after it.
pub(crate) async fn answer(
    shared: &SharedState,
    app: &App<'_>,
    mut backend: Backend,
    req: Request<Incoming>,
) -> Response<ProxyBody> {
    let project_id = app.project_id;
    let mut out = Outgoing::new(req);
    let mut moved = false;
    loop {
        match forward_request(shared, &backend, app, &mut out).await {
            Ok(resp) => return resp,
            Err(Failed::Other(e)) => {
                error!(project = %project_id, error = %e, "backend request failed");
                return bad_gateway();
            }
            // Once: an app that sleeps while it still owes an answer must not be woken over and over.
            Err(Failed::Stopped) if !moved && out.may_go_again() => {
                info!(project = %project_id, "the VM was stopped before it answered; asking the next");
                moved = true;
            }
            Err(Failed::Stopped) => {
                info!(project = %project_id, "the VM was stopped before it answered");
                return stopped();
            }
        }
        backend = match routed(shared, app).await {
            Some(next) => next,
            None => match woken(shared, app).await {
                Ok(next) => next,
                Err(refusal) => return refusal,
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

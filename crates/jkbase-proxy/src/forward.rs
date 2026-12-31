//! Forwarding to a backend — an infra loopback service (api/storage/auth/mail) or a tenant VM —
//! the 101 relay for upgrades, and the proxy's own error responses.

use crate::body::{ActivityBody, ProxyBody, UntilOver, activity_stamp, full_body};
use crate::headers::{ClientInfo, build_forward_headers};
use crate::visit::{App, Backend, Failed, Outgoing};
use crate::vm_ends::Life;
use crate::{SITE_HEADER, SharedState};
use anyhow::{Result, anyhow};
use http_body_util::BodyExt;
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::future::Future;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::error;

pub(crate) fn payment_required(reason: &str) -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::PAYMENT_REQUIRED)
        .header("Content-Type", "text/plain")
        .body(full_body(format!("project over quota: {reason}")))
        .unwrap()
}

pub(crate) fn bad_gateway() -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .header("Content-Type", "text/plain")
        .body(full_body("bad gateway"))
        .unwrap()
}

pub(crate) fn not_found(project_id: &str) -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header("Content-Type", "text/plain")
        .body(full_body(format!("project not found: '{project_id}'")))
        .unwrap()
}

/// A bare 404 that names nothing — for paths the edge refuses outright.
pub(crate) fn not_found_plain() -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header("Content-Type", "text/plain")
        .body(full_body("not found"))
        .unwrap()
}

/// Drive the backend client connection. When the request may upgrade, the
/// connection future must run `with_upgrades()` so the raw stream can be
/// reclaimed from the 101 response; otherwise the plain future is fine.
pub(crate) fn spawn_backend_conn<B>(
    conn: hyper::client::conn::http1::Connection<TokioIo<tokio::net::TcpStream>, B>,
    upgrade: bool,
) where
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    if upgrade {
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
    } else {
        tokio::spawn(async move {
            let _ = conn.await;
        });
    }
}

/// A backend answered `101 Switching Protocols`. Splice the two upgraded byte
/// streams together (via [`jkbase_wsproxy::spawn_upgrade_relay`], which bounds
/// concurrency with `relay_permits` and reaps an idle relay after
/// `relay_idle_timeout`) and return the 101 — with its headers sanitized — so hyper
/// finishes the client-side switch (only because the listener runs
/// `serve_connection(...).with_upgrades()`).
///
/// `client_upgrade` is the `OnUpgrade` captured from the inbound request BEFORE its
/// body was moved into the backend request. A backend `101` with no client upgrade
/// becomes `502`; a relay refused by the cap becomes `503`. `cancel` ends the relay.
pub(crate) fn relay_upgrade(
    client_upgrade: Option<hyper::upgrade::OnUpgrade>,
    mut backend_resp: Response<hyper::body::Incoming>,
    shared: &SharedState,
    strip_hsts: bool,
    on_activity: Option<Arc<dyn Fn() + Send + Sync>>,
    cancel: Option<CancellationToken>,
) -> Response<ProxyBody> {
    use jkbase_wsproxy::UpgradeOutcome;
    match jkbase_wsproxy::spawn_upgrade_relay(
        client_upgrade,
        &mut backend_resp,
        shared.relay_idle_timeout,
        &shared.relay_permits,
        on_activity,
        cancel,
    ) {
        UpgradeOutcome::Relayed => {}
        UpgradeOutcome::Unsolicited => {
            error!("backend sent 101 without a client upgrade request");
            return bad_gateway();
        }
        UpgradeOutcome::CapReached => {
            error!("in-flight upgrade cap reached; refusing relay");
            return upgrades_overloaded();
        }
    }

    let mut headers = backend_resp.headers().clone();
    // Preserve Connection+Upgrade (they carry the switch); strip the rest.
    jkbase_wsproxy::sanitize_response_headers(&mut headers, &shared.domain, strip_hsts, true);
    let mut builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
    for (key, value) in &headers {
        builder = builder.header(key, value);
    }
    builder.body(full_body(Bytes::new())).unwrap()
}

/// 503 for an upgrade refused because the shared edge's in-flight-upgrade cap is full.
pub(crate) fn upgrades_overloaded() -> Response<ProxyBody> {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header("Content-Type", "text/plain")
        .header("Retry-After", "5")
        .body(full_body("too many concurrent upgrades, please retry"))
        .unwrap()
}

pub(crate) async fn forward_to_api(
    shared: &SharedState,
    api_addr: &str,
    client: ClientInfo,
    mut req: Request<hyper::body::Incoming>,
) -> Result<Response<ProxyBody>> {
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let uri = format!("http://{api_addr}{path}");

    let upgrade = jkbase_wsproxy::is_upgrade_request(req.headers());
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));

    let stream = tokio::net::TcpStream::connect(api_addr).await?;
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;
    spawn_backend_conn(conn, upgrade);

    // Strips host, the platform's own headers, and any client-supplied identity headers,
    // then stamps the verified ones (anti-spoof).
    let mut builder = Request::builder().method(req.method()).uri(&uri);
    for (key, value) in &build_forward_headers(req.headers(), client, true) {
        builder = builder.header(key, value);
    }
    let proxy_req = builder.body(req.into_body()).unwrap();

    let resp = sender.send_request(proxy_req).await?;
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        // Infra hosts (api/storage/auth): keep their HSTS (`strip_hsts = false`) and never
        // re-stamp — they are in-process loopback services, not hibernatable tenant VMs.
        return Ok(relay_upgrade(
            client_upgrade,
            resp,
            shared,
            false,
            None,
            None,
        ));
    }
    let status = resp.status();
    let mut headers = resp.headers().clone();
    // Drop hop-by-hop + any apex-scoped Set-Cookie even for infra: the platform's own
    // session cookie must never be apex-scoped (it would leak to every tenant). HSTS
    // is kept — the console/API legitimately set their transport policy.
    jkbase_wsproxy::sanitize_response_headers(&mut headers, &shared.domain, false, false);
    // Stream the backend body through instead of buffering it in proxy RAM — an
    // object download (or any large tenant response) must not sit wholly in memory.
    let body = resp.into_body().map_err(std::io::Error::other).boxed();

    let mut builder = Response::builder().status(status);
    for (key, value) in &headers {
        builder = builder.header(key, value);
    }
    Ok(builder.body(body).unwrap())
}

/// The connection to the VM of `life`. Its own result comes first: one that was made counts as made,
/// whenever the VM ended. One from around then may be to either VM, so it isn't used.
async fn reached<T>(
    connect: impl Future<Output = std::io::Result<T>>,
    life: &Life,
) -> Result<T, Failed> {
    use std::io::ErrorKind::{ConnectionRefused, HostUnreachable};
    let connected = tokio::select! {
        biased;
        r = connect => r,
        () = life.stopped() => return Err(Failed::Unreached(anyhow!("the VM was stopped"))),
    };
    match connected {
        Ok(_) if life.has_stopped() => Err(Failed::Stopped),
        Ok(stream) => Ok(stream),
        // The next VM has no network yet, or its agent doesn't listen yet.
        Err(e)
            if life.has_stopped()
                || life.in_gap() && matches!(e.kind(), ConnectionRefused | HostUnreachable) =>
        {
            Err(Failed::Unreached(e.into()))
        }
        Err(e) => Err(Failed::Other(e.into())),
    }
}

/// Hand `out` to the tenant VM `backend`. Nothing bounds how long the app may take, only the end of
/// its VM ([`crate::vm_ends`]).
pub(crate) async fn forward_request(
    shared: &SharedState,
    backend: &Backend,
    app: &App<'_>,
    out: &mut Outgoing,
) -> Result<Response<ProxyBody>, Failed> {
    let (backend_ip, life) = (&backend.ip, &backend.life);
    let port = shared.backend_port;
    let path_and_query = (out.head.uri.path_and_query()).map_or("/", |pq| pq.as_str());
    let uri = format!("http://{backend_ip}:{port}{path_and_query}");

    let connect = tokio::net::TcpStream::connect(format!("{backend_ip}:{port}"));
    let stream = reached(connect, life).await?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    spawn_backend_conn(conn, out.client_upgrade.is_some());

    // Drops the platform's own headers from a client's request (it must not pick the served site,
    // nor pass for the scheduler) and any inbound client-identity headers, then stamps the
    // verified client IP + scheme. The proxy is the sole authority for all of them.
    let mut builder = Request::builder().method(out.head.method.clone()).uri(&uri);
    for (key, value) in &build_forward_headers(&out.head.headers, app.client, false) {
        builder = builder.header(key, value);
    }
    if let Some(site) = app.site {
        builder = builder.header(SITE_HEADER, site);
    }
    let proxy_req = builder.body(out.send_body()).unwrap();

    // An answer that is there already counts, whatever became of the VM since.
    let resp = tokio::select! {
        biased;
        r = sender.send_request(proxy_req) => match r {
            Err(_) if life.has_stopped() => return Err(Failed::Stopped),
            r => r?,
        },
        () = life.stopped() => return Err(Failed::Stopped),
    };
    // Re-stamp activity on frame flow so a long-lived WS splice or streamed response keeps its
    // VM warm — the connection never re-enters `proxy_request` after this (wake-on-WS).
    let on_activity = activity_stamp(&shared.activity, app.project_id);
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        // Tenant backend (untrusted): strip HSTS too — the platform owns transport
        // policy for `*.{domain}`.
        return Ok(relay_upgrade(
            out.client_upgrade.take(),
            resp,
            shared,
            true,
            on_activity,
            Some(life.over()),
        ));
    }
    let status = resp.status();
    let mut headers = resp.headers().clone();
    jkbase_wsproxy::sanitize_response_headers(&mut headers, &shared.domain, true, false);
    // Stream the backend body through instead of buffering it in proxy RAM — an
    // object download (or any large tenant response) must not sit wholly in memory.
    let raw = resp.into_body().map_err(std::io::Error::other);
    let raw = UntilOver::new(raw, life.over()).boxed();
    // Wrap streamed bodies so an SSE/chunked stream re-stamps activity per frame (throttled);
    // a short response completes before the throttle re-fires, so this is a no-op for it.
    let body = match on_activity {
        Some(stamp) => ActivityBody::new(raw, stamp).boxed(),
        None => raw,
    };

    let mut builder = Response::builder().status(status);
    for (key, value) in &headers {
        builder = builder.header(key, value);
    }
    Ok(builder.body(body).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VmEnds;
    use std::future::{pending, ready};

    /// Whether any request may still go to another VM hangs on this alone.
    #[tokio::test]
    async fn a_connection_that_was_made_counts_though_its_vm_ended() {
        let refused = || ready(Err::<(), _>(std::io::ErrorKind::ConnectionRefused.into()));
        let ends = VmEnds::default();
        let up = ends.life("a");
        assert!(reached(ready(Ok(())), &up).await.is_ok());
        assert!(matches!(
            reached(refused(), &up).await,
            Err(Failed::Other(_))
        ));
        let gap = ends.gap("a");
        let between = ends.life("a");
        drop(gap);
        let r = reached(refused(), &between).await;
        assert!(matches!(r, Err(Failed::Unreached(_))));
        ends.over("a");
        let made = reached(ready(Ok(())), &up).await;
        assert!(matches!(made, Err(Failed::Stopped)));
        let r = reached(pending::<std::io::Result<()>>(), &up).await;
        assert!(matches!(r, Err(Failed::Unreached(_))));
    }
}

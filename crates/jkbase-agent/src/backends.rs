//! The agent's tenant backends: the streaming proxy to a server app and the request/response
//! function invocation, plus the response-body plumbing they share with the handler.

use crate::AgentState;
use crate::function_runtime::FunctionRequest;
use http_body_util::{BodyExt, Full, Limited, combinators::BoxBody};
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use tracing::error;

/// Unified agent response body. Most branches build a buffered [`Full`] (health, control
/// endpoints, errors, static files); the tenant server-app proxy STREAMS the app's response
/// through instead of buffering it (so an SSE/chunked feed flushes frame-by-frame, and a large
/// download isn't loaded wholly into guest RAM). A boxed body lets both coexist in one handler.
pub(crate) type AgentBody = BoxBody<Bytes, std::io::Error>;

/// Box a buffered [`Full`] response into [`AgentBody`] (the `Full` error is `Infallible`, mapped
/// to the `io::Error` the boxed type declares — the closure is never called).
pub(crate) fn box_full(resp: Response<Full<Bytes>>) -> Response<AgentBody> {
    resp.map(|b| b.map_err(|e: std::convert::Infallible| match e {}).boxed())
}

/// Box a buffered byte body into [`AgentBody`].
pub(crate) fn full_body(b: impl Into<Bytes>) -> AgentBody {
    Full::new(b.into())
        .map_err(|e: std::convert::Infallible| match e {})
        .boxed()
}

/// `426 Upgrade Required` — a function backend is strictly request/response and cannot be
/// coerced into a long-lived/streaming connection (P0-INGRESS-UPGRADE). Long-lived traffic
/// must target a `server`.
pub(crate) fn upgrade_required_response() -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::UPGRADE_REQUIRED)
        .header("content-type", "text/plain")
        .body(Full::new(Bytes::from(
            "upgrade not supported on a function route; use a server backend",
        )))
        .unwrap()
}

/// `404 Not Found` for a declared-but-missing function route. Deliberately does NOT fall
/// through to static serving — a misspelled/undeployed function must not expose the static
/// site or the metadata image's `_`-prefixed control files.
pub(crate) fn not_found_response() -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header("content-type", "text/plain")
        .body(Full::new(Bytes::from("not found")))
        .unwrap()
}

pub(crate) async fn proxy_to_server(
    port: u16,
    mut req: Request<hyper::body::Incoming>,
) -> Response<AgentBody> {
    let addr = format!("127.0.0.1:{port}");
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();

    // Capture the client-side upgrade future before the body is consumed.
    let upgrade = jkbase_wsproxy::is_upgrade_request(req.headers());
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));

    let stream = match tokio::net::TcpStream::connect(&addr).await {
        Ok(s) => s,
        Err(e) => {
            error!(port, error = %e, "failed to connect to server");
            return Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(full_body("server not available"))
                .unwrap();
        }
    };

    let io = TokioIo::new(stream);
    let (mut sender, conn) = match hyper::client::conn::http1::handshake(io).await {
        Ok(pair) => pair,
        Err(e) => {
            error!(port, error = %e, "server handshake failed");
            return Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(full_body("server handshake failed"))
                .unwrap();
        }
    };
    // The connection future must keep running to drive an upgrade; with_upgrades()
    // lets the raw stream be reclaimed from the 101 response.
    if upgrade {
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
    } else {
        tokio::spawn(async move {
            let _ = conn.await;
        });
    }

    let mut builder = Request::builder().method(req.method()).uri(&path);
    for (key, value) in req.headers() {
        builder = builder.header(key, value);
    }
    let proxy_req = builder.body(req.into_body()).unwrap();

    match sender.send_request(proxy_req).await {
        Ok(mut resp) if resp.status() == StatusCode::SWITCHING_PROTOCOLS => {
            use jkbase_wsproxy::UpgradeOutcome;
            // The edge proxy sanitizes headers before they reach the client; here we
            // just splice (the container is this tenant's own code — intra-tenant hop).
            match jkbase_wsproxy::spawn_upgrade_relay(
                client_upgrade,
                &mut resp,
                jkbase_wsproxy::DEFAULT_RELAY_IDLE_TIMEOUT,
                upgrade_permits(),
                // In-VM hop inside the tenant's own container — no host idle tracker to
                // re-stamp (the edge proxy owns wake-on-WS keep-warm, not the agent).
                None,
            ) {
                UpgradeOutcome::Relayed => {
                    let mut builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
                    for (key, value) in resp.headers() {
                        builder = builder.header(key, value);
                    }
                    builder.body(full_body(Bytes::new())).unwrap()
                }
                UpgradeOutcome::Unsolicited => {
                    error!("container sent 101 without a client upgrade request");
                    Response::builder()
                        .status(StatusCode::BAD_GATEWAY)
                        .body(full_body("unsolicited upgrade"))
                        .unwrap()
                }
                UpgradeOutcome::CapReached => {
                    error!("in-flight upgrade cap reached; refusing relay");
                    Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .header("Retry-After", "5")
                        .body(full_body("too many concurrent upgrades"))
                        .unwrap()
                }
            }
        }
        Ok(resp) => {
            let status = resp.status();
            let headers = resp.headers().clone();
            // Stream the app's response through instead of buffering it: an SSE/chunked feed must
            // flush frame-by-frame (a buffered `collect()` never completes on an endless stream),
            // and a large download must not sit wholly in guest RAM.
            let body = resp.into_body().map_err(std::io::Error::other).boxed();
            let mut builder = Response::builder().status(status);
            for (key, value) in &headers {
                // Drop framing hop-by-hop headers: hyper re-frames the streamed body from its own
                // size hint, so forwarding the backend's Transfer-Encoding/Connection verbatim
                // would double-frame. A finite response's Content-Length is kept (and honoured).
                let k = key.as_str();
                if k.eq_ignore_ascii_case("transfer-encoding")
                    || k.eq_ignore_ascii_case("connection")
                {
                    continue;
                }
                builder = builder.header(key, value);
            }
            builder.body(body).unwrap()
        }
        Err(e) => {
            error!(port, error = %e, "server request failed");
            Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(full_body("server request failed"))
                .unwrap()
        }
    }
}

/// Bound on concurrent in-flight relayed upgrades inside this agent (one tenant VM).
/// A relay holds a permit for its lifetime, so a flood of cheap WebSocket holds can't
/// pin unbounded fds + relay tasks. (Sanitization + the edge-wide cap live at the
/// proxy; this is the intra-VM backstop.)
pub(crate) fn upgrade_permits() -> &'static Arc<tokio::sync::Semaphore> {
    static PERMITS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(256)));
    &PERMITS
}

/// Bound on concurrent function invocations inside this agent (one tenant VM). Caps the
/// peak CPU/threads/memory a flood of (possibly slow, fuel-heavy) functions can pin in the
/// process that also serves this project's sites + servers. Waiters queue rather than 503.
pub(crate) fn function_permits() -> &'static Arc<tokio::sync::Semaphore> {
    static PERMITS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(32)));
    &PERMITS
}

/// Max request body bytes marshalled into a function (matches the response cap). The body
/// is fully buffered here, upstream of the runtime, so the bound belongs here.
pub(crate) const MAX_REQUEST_BODY: usize = 10 * 1024 * 1024;

pub(crate) async fn invoke_function(
    state: Arc<AgentState>,
    name: &str,
    req: Request<hyper::body::Incoming>,
) -> Response<Full<Bytes>> {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();

    let body = match Limited::new(req.into_body(), MAX_REQUEST_BODY)
        .collect()
        .await
    {
        Ok(b) => b.to_bytes().to_vec(),
        Err(_) => {
            return Response::builder()
                .status(StatusCode::PAYLOAD_TOO_LARGE)
                .body(Full::new(Bytes::from("request body too large")))
                .unwrap();
        }
    };

    let func_req = FunctionRequest {
        method,
        path,
        query,
        headers,
        body,
    };

    // Hold a concurrency permit for the duration of the invocation (see function_permits).
    let _permit = function_permits()
        .clone()
        .acquire_owned()
        .await
        .expect("function semaphore is never closed");

    let func_resp = match state.functions.invoke(name, func_req).await {
        Ok(r) => r,
        Err(e) => {
            // Log the detail server-side; return a GENERIC body — the error string can carry
            // request-derived data (headers/paths a caller controls) and must not be
            // reflected back from the platform-trusted agent (review H1).
            error!(function = name, error = %e, "function invocation error");
            return Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(Full::new(Bytes::from("function error")))
                .unwrap();
        }
    };

    let mut builder = Response::builder().status(func_resp.status);
    for (key, value) in &func_resp.headers {
        builder = builder.header(key.as_str(), value.as_str());
    }
    builder
        .body(Full::new(Bytes::from(func_resp.body)))
        .unwrap()
}

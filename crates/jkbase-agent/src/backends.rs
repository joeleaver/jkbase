//! The agent's tenant backends: the streaming proxy to a server app and the request/response
//! function invocation, plus the response-body plumbing they share with the handler.

use crate::AgentState;
use crate::container_supervisor::{Phase, Readiness, RouteTarget};
use crate::function_runtime::FunctionRequest;
use http_body_util::{BodyExt, Full, Limited, combinators::BoxBody};
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::net::TcpStream;
use tracing::{error, warn};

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

/// `Retry-After` (seconds) on a 503 for a server that is starting or restarting: short, since a
/// cold start usually finishes within seconds and the restart backoff starts at 1 s.
const STARTING_RETRY_AFTER: &str = "5";

/// `503 Service Unavailable` + `Retry-After` for a server that can't take the request YET.
fn server_unavailable(body: &'static str) -> Response<AgentBody> {
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header("content-type", "text/plain")
        .header("Retry-After", STARTING_RETRY_AFTER)
        .body(full_body(body))
        .unwrap()
}

/// Connect to a server app on `port`, waiting out its cold start.
///
/// A just-spawned server gets its startup window to start accepting (see
/// `container_supervisor::readiness`): the request parks on the server's shared readiness signal
/// — no connect polling of its own — so the first visitor after a cold boot is served, not 502'd.
/// One who comes while a process is being started waits for that first, no longer than a window.
/// - process exited (crashed, or in restart backoff) or its start failed, and nothing accepts →
///   503 + `Retry-After`, at once. Still one connect first: a start command that daemonizes
///   (`pm2 start`, `server &`) exits while its orphaned child serves the port, and that must keep
///   being served;
/// - still not accepting when the window ends → 503 + `Retry-After` (later requests don't wait);
/// - was seen accepting, now refused → a real outage: 502, at once.
///
/// The one connect here per request is the proxy's own connect, not a retry loop.
pub(crate) async fn connect_to_server(
    port: u16,
    readiness: &Readiness,
) -> Result<TcpStream, Response<AgentBody>> {
    let seen = readiness.settled().await;
    let phase = seen.phase;
    match TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await {
        Ok(stream) => {
            // A late binder past its window is promoted by its first successful connect (a no-op
            // after `Exited`: a daemonized orphan is served, but the phase stays terminal).
            readiness.connected(seen);
            Ok(stream)
        }
        Err(e) if phase == Phase::Exited => {
            warn!(port, error = %e, "server process is not running; answering 503");
            Err(server_unavailable(
                "app server is not running; retry shortly",
            ))
        }
        Err(e) if phase == Phase::Ready => {
            error!(port, error = %e, "failed to connect to server");
            Err(Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header("content-type", "text/plain")
                .body(full_body("server not available"))
                .unwrap())
        }
        Err(e) => {
            warn!(port, ?phase, error = %e, "server not accepting after its startup window; answering 503");
            Err(server_unavailable("app server is starting; retry shortly"))
        }
    }
}

pub(crate) async fn proxy_to_server(
    target: RouteTarget,
    mut req: Request<hyper::body::Incoming>,
) -> Response<AgentBody> {
    let port = target.port;
    let path = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();

    // Capture the client-side upgrade future before the body is consumed.
    let upgrade = jkbase_wsproxy::is_upgrade_request(req.headers());
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));

    let stream = match connect_to_server(port, &target.readiness).await {
        Ok(s) => s,
        Err(resp) => return resp,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container_supervisor::test_support::{alive_child, free_port, until_refused};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::process::Command;
    use tokio::time::Instant;

    /// A stand-in for the agent: every request goes through `proxy_to_server` to `port`, gated by
    /// `readiness`. Returns the address to send requests to.
    async fn agent_in_front_of(port: u16, readiness: Readiness) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let readiness = readiness.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req| {
                        let target = RouteTarget {
                            port,
                            readiness: readiness.clone(),
                        };
                        async move { Ok::<_, hyper::Error>(proxy_to_server(target, req).await) }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        addr
    }

    /// A trivial HTTP app on `port` answering every request `200 hello`.
    async fn serve_app(port: u16) {
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let svc = service_fn(|_req| async {
                        Ok::<_, hyper::Error>(Response::new(Full::new(Bytes::from("hello"))))
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
    }

    /// `GET /` through the agent → (status, Retry-After, body, elapsed).
    async fn get(agent: SocketAddr) -> (u16, Option<String>, String, Duration) {
        let t0 = Instant::now();
        let stream = TcpStream::connect(agent).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(conn);
        let req = Request::get("/")
            .header("host", "app.example")
            .body(http_body_util::Empty::<Bytes>::new())
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        let status = resp.status().as_u16();
        let retry = resp
            .headers()
            .get("retry-after")
            .map(|v| v.to_str().unwrap().to_string());
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            retry,
            String::from_utf8_lossy(&body).into_owned(),
            t0.elapsed(),
        )
    }

    /// Less than any startup window here that it could have waited out, with room for a busy machine.
    const AT_ONCE: Duration = Duration::from_secs(2);

    /// The incident: the first request after a cold boot lands before the app has bound its port.
    /// It must wait for the bind and get the app's answer, not a 502.
    #[tokio::test]
    async fn the_first_request_waits_for_a_late_binding_app() {
        let port = free_port().await;
        let child = alive_child();
        let r = Readiness::track("app", port, child.id(), Duration::from_secs(10));
        let agent = agent_in_front_of(port, r).await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            serve_app(port).await;
        });
        let (status, _, body, took) = get(agent).await;
        assert_eq!((status, body.as_str()), (200, "hello"));
        assert!(took >= Duration::from_millis(700), "{took:?}");
        // Once ready, requests go straight through.
        let (status, _, _, took) = get(agent).await;
        assert_eq!(status, 200);
        assert!(took < AT_ONCE, "{took:?}");
    }

    /// An app that never listens holds a request only until its startup window ends, then gets a
    /// retryable 503 — and later requests don't wait at all.
    ///
    /// The clock is paused, so it moves only by what is waited for: no machine is too slow for the
    /// bounds, and the window takes no real time.
    #[tokio::test(start_paused = true)]
    async fn an_app_that_never_binds_gets_503_after_the_window() {
        let port = free_port().await;
        let child = alive_child();
        let window = Duration::from_secs(3);
        let t0 = Instant::now(); // before the window starts, so never less than all of it
        let r = Readiness::track("app", port, child.id(), window);
        let agent = agent_in_front_of(port, r).await;
        let (status, retry, body, _) = get(agent).await;
        let waited = t0.elapsed();
        assert_eq!(status, 503);
        assert_eq!(retry.as_deref(), Some(STARTING_RETRY_AFTER));
        assert_eq!(body, "app server is starting; retry shortly");
        assert!(
            waited >= window && waited < window + Duration::from_secs(1),
            "{waited:?}"
        );
        let (status, _, _, took) = get(agent).await;
        assert_eq!(status, 503);
        assert!(took < AT_ONCE, "{took:?}");
    }

    /// A late binder past its window is served by the next request (and promoted to ready).
    #[tokio::test]
    async fn an_app_binding_after_its_window_is_served() {
        let port = free_port().await;
        let child = alive_child();
        let r = Readiness::track("app", port, child.id(), Duration::from_millis(200));
        let agent = agent_in_front_of(port, r.clone()).await;
        assert_eq!(get(agent).await.0, 503);
        serve_app(port).await;
        assert_eq!(get(agent).await.0, 200);
        assert_eq!(r.phase(), Phase::Ready);
    }

    /// A process that dies while starting releases its waiters at once with a retryable 503,
    /// instead of holding them for the whole window.
    #[tokio::test]
    async fn an_app_that_exits_gets_a_fast_503() {
        let port = free_port().await;
        let child = Command::new("sh")
            .args(["-c", "sleep 0.3; exit 1"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let r = Readiness::track("app", port, child.id(), Duration::from_secs(20));
        let agent = agent_in_front_of(port, r).await;
        let (status, retry, body, took) = get(agent).await;
        assert_eq!(status, 503);
        assert_eq!(retry.as_deref(), Some(STARTING_RETRY_AFTER));
        assert_eq!(body, "app server is not running; retry shortly");
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    /// A start command that daemonizes: the tracked process exits at once while an orphan it left
    /// behind serves the port. That app was always served and must stay served, not 503'd as
    /// "not running".
    #[tokio::test]
    async fn a_daemonizing_start_command_is_still_served() {
        let port = free_port().await;
        let mut child = Command::new("true").spawn().unwrap();
        let r = Readiness::track("app", port, child.id(), Duration::from_secs(20));
        let _ = child.wait().await;
        assert_eq!(r.settled().await.phase, Phase::Exited);
        serve_app(port).await; // the "orphan"
        let agent = agent_in_front_of(port, r.clone()).await;
        let (status, _, body, _) = get(agent).await;
        assert_eq!((status, body.as_str()), (200, "hello"));
        assert_eq!(r.phase(), Phase::Exited, "Exited stays terminal");
        // The supervisor starts the command again, which takes as long as the disk does.
        r.next("app", port, None, Duration::from_secs(20));
        let (status, _, body, took) = get(agent).await;
        assert_eq!((status, body.as_str()), (200, "hello"));
        assert!(took < AT_ONCE, "{took:?}");
    }

    /// Once an app has been seen accepting, a refused connect is a real outage: fail fast, 502.
    #[tokio::test]
    async fn a_ready_app_that_stops_listening_fails_fast() {
        let port = free_port().await;
        let child = alive_child();
        let r = Readiness::track("app", port, child.id(), Duration::from_secs(20));
        {
            let _l = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
            assert_eq!(r.settled().await.phase, Phase::Ready);
        }
        until_refused(port).await;
        let agent = agent_in_front_of(port, r).await;
        let (status, retry, body, took) = get(agent).await;
        assert_eq!((status, body.as_str()), (502, "server not available"));
        assert_eq!(retry, None);
        assert!(took < AT_ONCE, "{took:?}");
    }
}

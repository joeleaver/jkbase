//! The agent's HTTP front door on :80: `/_jkbase/*` control endpoints (host-only), static
//! sites, and dispatch of tenant routes to the server proxy or the function runtime.

use crate::AgentState;
use crate::backend_proxy::{extract_function_name, invoke_function, proxy_to_server};
use crate::db_engine::{DbHttpOp, handle_db_query, handle_db_rewrite_covers};
use crate::db_reach::{handle_db_backup, handle_db_restore, handle_db_splice};
use crate::routes::RouteKind;
use crate::sites::select_site;
use crate::{clock, static_server};
use anyhow::Result;
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use std::sync::Arc;
use tracing::{error, info};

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

pub(crate) async fn handle_request(
    state: Arc<AgentState>,
    req: Request<hyper::body::Incoming>,
    on_loopback: bool,
) -> Result<Response<AgentBody>, hyper::Error> {
    let path = req.uri().path().to_string();

    // [R3] Control endpoints are for the HOST (reached over the VM's eth0), never the
    // in-VM tenant app. Drop any `/_jkbase/*` that arrived on guest loopback — defense in
    // depth atop each endpoint's own auth (the `/_jkbase/db` splice secret). 404 (not 403)
    // so a probing tenant can't even confirm the endpoint exists.
    if on_loopback && path.starts_with("/_jkbase/") {
        return Ok(box_full(not_found_response()));
    }

    if path == "/_jkbase/health" {
        return Ok(box_full(health_response(&state).await));
    }

    if path == "/_jkbase/db" {
        return Ok(box_full(handle_db_splice(state, req).await));
    }

    if path == "/_jkbase/db/backup" {
        return Ok(box_full(handle_db_backup(state, req).await));
    }

    if path == "/_jkbase/db/restore" {
        return Ok(box_full(handle_db_restore(state, req).await));
    }

    if path == "/_jkbase/db/query" {
        return Ok(box_full(handle_db_query(state, req, DbHttpOp::Query).await));
    }

    if path == "/_jkbase/db/schema" {
        return Ok(box_full(
            handle_db_query(state, req, DbHttpOp::Schema).await,
        ));
    }

    if path == "/_jkbase/db/status" {
        return Ok(box_full(
            handle_db_query(state, req, DbHttpOp::Status).await,
        ));
    }

    if path == "/_jkbase/db/rewrite-covers" {
        return Ok(box_full(handle_db_rewrite_covers(state, req).await));
    }

    if path == "/_jkbase/sync" {
        unsafe { libc::sync() };
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .body(full_body("{\"synced\":true}"))
            .unwrap());
    }

    if path == "/_jkbase/resync-clock" {
        return Ok(box_full(resync_clock_response(req).await));
    }

    if path == "/_jkbase/logs" || path.starts_with("/_jkbase/logs?") {
        return Ok(box_full(logs_response(&state, &req).await));
    }

    // Walk the tenant route table, dispatching by backend kind. A FUNCTION route is
    // request/response only: an upgrade to it gets 426 (before the body is buffered) and a
    // declared-but-missing function 404s WITHOUT falling through to static — so a misspelled
    // function name can't accidentally serve the static site or probe the metadata image.
    // A SERVER route that matches but has no running backend falls through (unchanged).
    for route in &state.route_config {
        let prefix = route.prefix.trim_end_matches('*');
        if !path.starts_with(prefix) {
            continue;
        }
        match route.kind {
            RouteKind::Server => {
                if let Some(port) = state.containers.get_server_for_route(&route.name).await {
                    return Ok(proxy_to_server(port, req).await);
                }
            }
            RouteKind::Function => {
                if jkbase_wsproxy::is_upgrade_request(req.headers()) {
                    return Ok(box_full(upgrade_required_response()));
                }
                if state.functions.has_function(&route.name) {
                    // Own the name so nothing borrows `state.route_config` across the move.
                    let name = route.name.clone();
                    info!(function = %name, path = %path, "routing to function (route)");
                    return Ok(box_full(invoke_function(state.clone(), &name, req).await));
                }
                return Ok(box_full(not_found_response()));
            }
        }
    }

    // Legacy implicit function route: `/functions/{name}`. Same request/response rules —
    // 426 on upgrade, 404 (no fallthrough) on a missing function.
    if let Some(func_name) = extract_function_name(&path) {
        if jkbase_wsproxy::is_upgrade_request(req.headers()) {
            return Ok(box_full(upgrade_required_response()));
        }
        if state.functions.has_function(&func_name) {
            info!(function = %func_name, path = %path, "routing to function");
            return Ok(box_full(invoke_function(state, &func_name, req).await));
        }
        return Ok(box_full(not_found_response()));
    }

    // Static sites. The proxy sets X-Jkbase-Site (stripped from inbound, so trusted) when
    // the request's hostname is bound to a site; `select_site` mounts that host's root
    // site plus any longer-prefix site, and otherwise picks by prefix alone.
    let host_site = req
        .headers()
        .get("x-jkbase-site")
        .and_then(|v| v.to_str().ok());
    if let Some((site, sub_path)) = select_site(&state.sites, host_site, &path) {
        return static_server::handle_static_with_path(
            &site.root,
            sub_path,
            site.spa,
            &static_server::ReqConds::from_headers(req.headers()),
        )
        .await
        .map(box_full);
    }

    // Fall through to default static file serving. handle_static serves the image
    // ROOT, which holds the host-internal `_`-prefixed control files
    // (`_servers/*.json` carries the app env, plus `_routes`/`_sites`/`_layers`/
    // `_layerpaths`/`_functions`) — so it refuses any request that resolves onto a
    // `_`-prefixed top-level entry, keeping tenant config off the public surface.
    // (Site roots `_site_<name>/` are served via the site paths above, where
    // `_`-prefixed framework dirs like `_next/` remain legitimate.)
    static_server::handle_static(&state.serve_dir, req)
        .await
        .map(box_full)
}

pub(crate) async fn health_response(state: &AgentState) -> Response<Full<Bytes>> {
    let functions = state.functions.list_functions();
    let servers = state.containers.status().await;
    let body = serde_json::json!({
        "status": "ok",
        "pid": std::process::id(),
        "serve_dir": state.serve_dir.display().to_string(),
        "functions_loaded": functions,
        "functions_dir_exists": state.functions_dir.exists(),
        "functions_dir": state.functions_dir.display().to_string(),
        "servers": servers,
        // The cold-boot managed-DB start gate: `waiting` / `unavailable` / `failed` mean the
        // app servers are being held because the database is not (yet) serving.
        "db_start_gate": state.db_gate.get(),
        // Echoed so the host's VM re-adoption path can detect agent-protocol skew at adopt
        // time and force-recycle instead of re-adopting an incompatible old agent (§9).
        "agent_protocol": jkbase_common::AGENT_PROTOCOL_VERSION,
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .header(
            jkbase_common::AGENT_PROTOCOL_HEADER,
            jkbase_common::AGENT_PROTOCOL_VERSION.to_string(),
        )
        .body(Full::new(Bytes::from(
            serde_json::to_vec_pretty(&body).unwrap(),
        )))
        .unwrap()
}

/// Re-discipline the guest wall clock on demand by stepping CLOCK_REALTIME straight
/// to the host's PTP time. The host POSTs this right after resuming a restored
/// snapshot — the guest clock is frozen at snapshot time, so it lags by the paused
/// duration; stepping it now (rather than waiting for chrony's next poll) means the
/// first request after wake already sees correct time. chrony keeps disciplining.
pub(crate) async fn resync_clock_response(
    _req: Request<hyper::body::Incoming>,
) -> Response<Full<Bytes>> {
    let r = clock::resync_now();
    if r.ok {
        info!(detail = %r.detail, "clock resynced (direct PHC step)");
    } else {
        error!(detail = %r.detail, "clock resync failed");
    }
    let body = serde_json::json!({ "ok": r.ok, "detail": r.detail });
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
        .unwrap()
}

pub(crate) async fn logs_response(
    state: &AgentState,
    req: &Request<hyper::body::Incoming>,
) -> Response<Full<Bytes>> {
    let query = req.uri().query().unwrap_or("");
    let param = |key: &str| -> Option<u64> {
        query
            .split('&')
            .find_map(|p| p.strip_prefix(key))
            .and_then(|v| v.parse().ok())
    };

    // `since` (incremental cursor) takes precedence over `limit` (tail). Read the
    // unified sink directly: it carries both server output and function egress
    // events under one `(boot_id, seq)` cursor space.
    let lines = if let Some(since) = param("since=") {
        state.log_sink.get_logs_since(since).await
    } else {
        let limit = param("limit=").unwrap_or(200) as usize;
        state.log_sink.get_logs(limit).await
    };

    let resp = jkbase_common::logs::LogsResponse {
        boot_id: state.log_sink.boot_id().to_string(),
        lines,
    };
    let body = serde_json::to_vec(&resp).unwrap_or_default();
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container_supervisor::ContainerSupervisor;
    use crate::function_egress;
    use crate::function_runtime::FunctionRuntime;
    use crate::log_sink::LogSink;
    use crate::routes::load_route_config;
    use crate::sites::load_sites_config;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::path::Path;
    use tokio::net::TcpListener;

    /// Serve `serve_dir` through the agent's real request handler on a loopback port.
    async fn serve_agent(serve_dir: &Path) -> SocketAddr {
        serve_agent_with(serve_dir, None, None, true).await
    }

    /// [`serve_agent`] with the host-only DB secrets baked and the arrival plane chosen
    /// (`on_loopback == false` ⇒ as if the request came in over eth0 from the host).
    async fn serve_agent_with(
        serve_dir: &Path,
        db_splice_secret: Option<&str>,
        db_admin_token: Option<&str>,
        on_loopback: bool,
    ) -> SocketAddr {
        let log_sink = Arc::new(LogSink::new());
        let egress = function_egress::EgressContext::new(
            &jkbase_common::config::PlatformEgress::default(),
            log_sink.clone(),
        )
        .unwrap();
        let state = Arc::new(AgentState {
            serve_dir: serve_dir.to_path_buf(),
            functions_dir: serve_dir.join("_functions"),
            functions: FunctionRuntime::new(egress),
            containers: Arc::new(ContainerSupervisor::new(
                serve_dir.join("_servers"),
                HashMap::new(),
                log_sink.clone(),
            )),
            log_sink,
            route_config: load_route_config(serve_dir),
            sites: load_sites_config(serve_dir),
            db_splice_secret: db_splice_secret.map(str::to_string),
            db_admin_token: db_admin_token.map(str::to_string),
            db_gate: Arc::new(crate::db_ready::DbGate::new(
                crate::db_ready::DbStartGate::NotConfigured,
            )),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let state = state.clone();
                tokio::spawn(async move {
                    let svc =
                        service_fn(move |req| handle_request(state.clone(), req, on_loopback));
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        addr
    }

    /// `GET path` with an optional proxy-stamped site header → (status, body).
    async fn get(addr: SocketAddr, site: Option<&str>, path: &str) -> (u16, String) {
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(conn);
        let mut req = Request::get(path).header("host", "playweft.jkbase.app");
        if let Some(site) = site {
            req = req.header("x-jkbase-site", site);
        }
        let resp = sender
            .send_request(req.body(http_body_util::Empty::<Bytes>::new()).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// `method path` carrying `x-jkbase-db-secret: secret` (when given) → status.
    async fn db_call(addr: SocketAddr, method: &str, path: &str, secret: Option<&str>) -> u16 {
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(conn);
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "10.0.0.2");
        if let Some(s) = secret {
            req = req.header("x-jkbase-db-secret", s);
        }
        let resp = sender
            .send_request(req.body(http_body_util::Empty::<Bytes>::new()).unwrap())
            .await
            .unwrap();
        resp.status().as_u16()
    }

    /// `/_jkbase/health` carries the managed-DB start gate, so a DB that never came up (apps
    /// held) shows in the project status API rather than only as missing app servers.
    #[tokio::test]
    async fn health_reports_the_db_start_gate() {
        let dir = std::env::temp_dir().join(format!("jkagent-health-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let host = serve_agent_with(&dir, None, None, false).await;
        let (status, body) = get(host, None, "/_jkbase/health").await;
        assert_eq!(status, 200);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            json["db_start_gate"],
            serde_json::json!({"state": "not_configured"})
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The rewrite-covers seam fails closed before it ever dials the engine: a tenant on guest
    /// loopback, a missing or wrong splice secret, and a VM with no admin token baked all get the
    /// same 404 as an unknown path; a GET with the right secret can't start a mutating pass.
    /// (The engine leg itself is covered in `db_engine::tests`.)
    #[tokio::test]
    async fn rewrite_covers_is_host_only_secret_gated_and_post_only() {
        let dir = std::env::temp_dir().join(format!("jkagent-rwc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = "/_jkbase/db/rewrite-covers";

        let from_tenant = serve_agent_with(&dir, Some("s3cret"), Some("adm"), true).await;
        assert_eq!(db_call(from_tenant, "POST", p, Some("s3cret")).await, 404);

        let host = serve_agent_with(&dir, Some("s3cret"), Some("adm"), false).await;
        assert_eq!(db_call(host, "POST", p, None).await, 404);
        assert_eq!(db_call(host, "POST", p, Some("wrong")).await, 404);
        assert_eq!(db_call(host, "POST", p, Some("s3cre")).await, 404);
        assert_eq!(db_call(host, "GET", p, Some("s3cret")).await, 405);

        let no_db = serve_agent_with(&dir, None, None, false).await;
        assert_eq!(db_call(no_db, "POST", p, Some("s3cret")).await, 404);
        let no_admin = serve_agent_with(&dir, Some("s3cret"), None, false).await;
        assert_eq!(db_call(no_admin, "POST", p, Some("s3cret")).await, 404);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End to end through the real handler: the Playweft layout — a domain-bound SPA at
    /// the root and a second SPA at `/play` on the same host — plus a site bound to another
    /// domain, which this host must never serve.
    #[tokio::test]
    async fn a_bound_host_serves_a_longer_prefix_site_end_to_end() {
        let dir = std::env::temp_dir().join(format!("jkagent-sites-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (site, files) in [
            (
                "studio",
                &[("index.html", "STUDIO"), ("app.js", "studio-js")][..],
            ),
            (
                "play",
                &[("index.html", "PLAY"), ("assets/g.js", "play-js")][..],
            ),
            ("docs", &[("index.html", "DOCS")][..]),
        ] {
            for (name, body) in files {
                let f = dir.join(format!("_site_{site}")).join(name);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(f, body).unwrap();
            }
        }
        // As the deploy writes it: resolved sites, longest prefix first.
        std::fs::write(
            dir.join("_sites.json"),
            r#"[
              {"name":"play","public":"p","spa":true,"prefix":"/play","domain":"playweft"},
              {"name":"docs","public":"d","spa":false,"prefix":"/docs","domain":"docs.example.com"},
              {"name":"studio","public":"s","spa":true,"prefix":"/","domain":"playweft"}
            ]"#,
        )
        .unwrap();
        let addr = serve_agent(&dir).await;
        // The control plane may have recorded either site for the host.
        for host_site in ["studio", "play"] {
            let h = Some(host_site);
            assert_eq!(
                get(addr, h, "/").await,
                (200, "STUDIO".into()),
                "{host_site}"
            );
            assert_eq!(get(addr, h, "/app.js").await, (200, "studio-js".into()));
            assert_eq!(
                get(addr, h, "/verify").await,
                (200, "STUDIO".into()),
                "studio SPA fallback"
            );
            assert_eq!(
                get(addr, h, "/play/p123").await,
                (200, "PLAY".into()),
                "play SPA fallback"
            );
            assert_eq!(
                get(addr, h, "/play/assets/g.js").await,
                (200, "play-js".into())
            );
            assert_eq!(get(addr, h, "/playground").await, (200, "STUDIO".into()));
            // docs is bound elsewhere: on this host /docs is just a studio route.
            assert_eq!(get(addr, h, "/docs").await, (200, "STUDIO".into()));
        }
        // docs on its own host is its root.
        assert_eq!(get(addr, Some("docs"), "/").await, (200, "DOCS".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

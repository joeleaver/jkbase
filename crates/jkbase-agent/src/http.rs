//! The agent's HTTP request handler: host-only control endpoints, then the tenant's routes,
//! functions and static sites.

use crate::AgentState;
use crate::backends::{
    AgentBody, box_full, full_body, invoke_function, not_found_response, proxy_to_server,
    upgrade_required_response,
};
use crate::clock;
use crate::db_engine::{DbHttpOp, handle_db_query, handle_db_rewrite_covers};
use crate::db_reach::{handle_db_backup, handle_db_splice};
use crate::db_restore::handle_db_restore;
use crate::static_server;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use jkbase_routing::{
    Caller, ControlEndpoint, Decision, Method, Request as RoutingRequest, StaticRoot,
};
use std::sync::Arc;
use tracing::{error, info};

pub(crate) async fn handle_request(
    state: Arc<AgentState>,
    req: Request<hyper::body::Incoming>,
    from_guest: bool,
) -> Result<Response<AgentBody>, hyper::Error> {
    let path = req.uri().path().to_string();

    // [R3] Control endpoints are for the HOST (reached over the VM's eth0), never the in-VM
    // tenant app nor the public. See [`control_request_refused`].
    if control_request_refused(&path, from_guest, req.headers()) {
        return Ok(box_full(not_found_response()));
    }

    // Who answers is `jkbase_routing`'s decision (shared with the host proxy, so the two
    // cannot disagree); this loop does the I/O. The proxy sets X-Jkbase-Site (stripped from
    // inbound, so trusted) when the request's hostname is bound to a site.
    let request = RoutingRequest {
        caller: Caller::Vm,
        method: routing_method(req.method()),
        path: &path,
        upgrade: jkbase_wsproxy::is_upgrade_request(req.headers()),
        host_site: req
            .headers()
            .get("x-jkbase-site")
            .and_then(|v| v.to_str().ok()),
    };
    let mut decision = state.tables.decide(&request);
    loop {
        return match decision {
            Decision::Platform(endpoint) => control_endpoint(state.clone(), endpoint, req).await,
            // A SERVER route with no running backend falls through to whatever is next.
            Decision::Server { name, resume } => {
                match state.containers.get_server_for_route(name).await {
                    Some(target) => Ok(proxy_to_server(target, req).await),
                    None => {
                        decision = state.tables.resume(&request, resume);
                        continue;
                    }
                }
            }
            Decision::Function { name, legacy } => {
                if !state.functions.has_function(name) {
                    return Ok(box_full(not_found_response()));
                }
                // Own the name so nothing borrows `state` or `path` across the move of `req`.
                let name = name.to_string();
                if legacy {
                    info!(function = %name, path = %path, "routing to function");
                } else {
                    info!(function = %name, path = %path, "routing to function (route)");
                }
                Ok(box_full(invoke_function(state.clone(), &name, req).await))
            }
            Decision::UpgradeRequired => Ok(box_full(upgrade_required_response())),
            Decision::Static(target) => match target.root {
                StaticRoot::Site(site) => static_server::handle_static_with_path(
                    &state.serve_dir.join(site.dir_name()),
                    target.rest,
                    req.uri(),
                    target.spa,
                    &static_server::ReqConds::from_headers(req.headers()),
                )
                .await
                .map(|r| box_full(static_server::add_headers(r, &target))),
                // The deployment root, which holds the host-internal `_`-prefixed control
                // files (`_servers/*.json` carries the app env, plus `_routes`/`_sites`/
                // `_layers`/`_layerpaths`/`_functions`) — so `handle_static` refuses any
                // request that resolves onto a `_`-prefixed top-level entry, keeping tenant
                // config off the public surface. (Site roots `_site_<name>/` are served above,
                // where `_`-prefixed framework dirs like `_next/` remain legitimate.)
                StaticRoot::Image => static_server::handle_static(&state.serve_dir, req)
                    .await
                    .map(|r| box_full(static_server::add_headers(r, &target))),
            },
            // Only `Caller::Edge` is ever sent to the VM; this IS the VM.
            Decision::Vm(reason) => {
                error!(?reason, path = %path, "routing sent the VM's own request to the VM");
                Ok(box_full(not_found_response()))
            }
        };
    }
}

fn routing_method(method: &hyper::Method) -> Method {
    match *method {
        hyper::Method::GET => Method::Get,
        hyper::Method::HEAD => Method::Head,
        _ => Method::Other,
    }
}

/// One of the agent's own `/_jkbase/*` control endpoints, already fenced to the host.
async fn control_endpoint(
    state: Arc<AgentState>,
    endpoint: ControlEndpoint,
    req: Request<hyper::body::Incoming>,
) -> Result<Response<AgentBody>, hyper::Error> {
    Ok(match endpoint {
        ControlEndpoint::Health => box_full(health_response(&state).await),
        ControlEndpoint::Db => box_full(handle_db_splice(state, req).await),
        ControlEndpoint::DbBackup => box_full(handle_db_backup(state, req).await),
        ControlEndpoint::DbRestore => box_full(handle_db_restore(state, req).await),
        ControlEndpoint::DbQuery => box_full(handle_db_query(state, req, DbHttpOp::Query).await),
        ControlEndpoint::DbSchema => box_full(handle_db_query(state, req, DbHttpOp::Schema).await),
        ControlEndpoint::DbStatus => box_full(handle_db_query(state, req, DbHttpOp::Status).await),
        ControlEndpoint::DbRewriteCovers => box_full(handle_db_rewrite_covers(state, req).await),
        ControlEndpoint::Sync => {
            // sync(2) can take as long as the disks need to flush: run it on the blocking
            // pool, never on a runtime worker (a few concurrent syncs would stall every
            // connection).
            // SAFETY: sync(2) takes no arguments and touches no memory of ours.
            let _ = tokio::task::spawn_blocking(|| unsafe { libc::sync() }).await;
            Response::builder()
                .status(StatusCode::OK)
                .body(full_body("{\"synced\":true}"))
                .unwrap()
        }
        ControlEndpoint::ResyncClock => box_full(resync_clock_response(req).await),
        ControlEndpoint::Logs => box_full(logs_response(&state, &req).await),
        ControlEndpoint::WrongPasswords => {
            box_full(wrong_passwords_response(&state.log_sink, req.uri()))
        }
    })
}

/// Whether a `/_jkbase/*` request must be refused (404, not 403, so a prober can't even confirm
/// the endpoint exists) before any control handler runs. Two fences, each defense in depth atop
/// the other and atop each endpoint's own auth (the `/_jkbase/db*` splice secret):
///
/// - **from inside the guest** — the in-VM tenant app, over loopback or its own eth0 address
///   (see `serve::from_inside_guest`), which must never drive its own agent;
/// - **edge-forwarded** — a request bearing any of [`jkbase_common::EDGE_STAMPED_HEADERS`],
///   which the public proxy stamps on everything it forwards and no host→agent caller sends.
///   The proxy already refuses the whole namespace; this closes it again here should the two
///   ever disagree on what a path means. Edge-forwarded and host calls both arrive over eth0
///   from the host's bridge address, so only the stamp tells them apart.
///
/// Anything else under `/_jkbase/` that is not a control endpoint (a tenant's own
/// `[mail.inbound] route = "/_jkbase/mail"`, which the host POSTs to directly) falls through to
/// the tenant routes as before.
pub(crate) fn control_request_refused(
    path: &str,
    from_guest: bool,
    headers: &hyper::HeaderMap,
) -> bool {
    if !path.starts_with("/_jkbase/") {
        return false;
    }
    from_guest
        || jkbase_common::EDGE_STAMPED_HEADERS
            .iter()
            .any(|h| headers.contains_key(*h))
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
    let param = |key: &str| number_in_query(req.uri(), key);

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
    json_response(&resp)
}

/// Wrong passwords at the mail ports. Empty in a VM without a mail server.
pub(crate) fn wrong_passwords_response(
    sink: &crate::log_sink::LogSink,
    uri: &hyper::Uri,
) -> Response<Full<Bytes>> {
    let since = number_in_query(uri, "since=").unwrap_or(0);
    json_response(&sink.wrong_passwords.since(since, sink.boot_id()))
}

fn number_in_query(uri: &hyper::Uri, key: &str) -> Option<u64> {
    let mut params = uri.query().unwrap_or("").split('&');
    params.find_map(|p| p.strip_prefix(key))?.parse().ok()
}

fn json_response(body: &impl serde::Serialize) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec(body).unwrap_or_default();
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container_supervisor::{ContainerSupervisor, test_support::supervising};
    use crate::function_egress;
    use crate::function_runtime::FunctionRuntime;
    use crate::log_sink::LogSink;
    use crate::routing::load_tables;
    use http_body_util::BodyExt;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::net::SocketAddr;
    use std::path::Path;
    use tokio::net::TcpListener;

    mod site_headers;

    /// Serve `serve_dir` through the agent's real request handler on a loopback port.
    async fn serve_agent(serve_dir: &Path) -> SocketAddr {
        serve_agent_with(serve_dir, None, None, true).await
    }

    /// [`serve_agent`] with the host-only DB secrets baked and the arrival plane chosen
    /// (`from_guest == false` ⇒ as if the request came in over eth0 from the host).
    async fn serve_agent_with(
        serve_dir: &Path,
        db_splice_secret: Option<&str>,
        db_admin_token: Option<&str>,
        from_guest: bool,
    ) -> SocketAddr {
        let secrets = (db_splice_secret, db_admin_token);
        serve_agent_of(serve_dir, supervising(&[]), secrets, from_guest).await
    }

    /// [`serve_agent_with`] with the servers it routes to; `db_secrets` = (splice, admin).
    async fn serve_agent_of(
        serve_dir: &Path,
        containers: ContainerSupervisor,
        db_secrets: (Option<&str>, Option<&str>),
        from_guest: bool,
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
            containers: Arc::new(containers),
            log_sink,
            tables: load_tables(serve_dir),
            db_splice_secret: db_secrets.0.map(str::to_string),
            db_admin_token: db_secrets.1.map(str::to_string),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let state = state.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req| handle_request(state.clone(), req, from_guest));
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

    /// `method uri` with `headers`, sent as the host's callers send it → status.
    async fn call(addr: SocketAddr, method: &str, uri: &str, headers: &[(&str, &str)]) -> u16 {
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(conn);
        let mut req = Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let resp = sender
            .send_request(req.body(http_body_util::Empty::<Bytes>::new()).unwrap())
            .await
            .unwrap();
        resp.status().as_u16()
    }

    /// The host's callers (log shipper, liveness/protocol probes, watchdog) reach the control
    /// endpoints over eth0 exactly as they send them — absolute-form URI, no edge stamp — while
    /// the same request carrying any header the public proxy stamps is refused before a handler
    /// runs, and guest loopback is refused outright.
    #[tokio::test]
    async fn control_endpoints_answer_the_host_and_refuse_edge_and_loopback() {
        let dir = std::env::temp_dir().join(format!("jkagent-ctl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let host = serve_agent_with(&dir, None, None, false).await;
        let base = format!("http://{host}");

        for path in [
            "/_jkbase/health",
            "/_jkbase/logs?since=0",
            "/_jkbase/logs?limit=5",
            "/_jkbase/wrong-passwords?since=0",
        ] {
            assert_eq!(
                call(host, "GET", &format!("{base}{path}"), &[]).await,
                200,
                "{path}"
            );
            assert_eq!(
                call(host, "GET", path, &[("host", "jkbase")]).await,
                200,
                "{path}"
            );
        }
        // The watchdog's raw HTTP/1.0 probe, byte for byte.
        let mut s = tokio::net::TcpStream::connect(host).await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        s.write_all(b"GET /_jkbase/health HTTP/1.0\r\nHost: jkbase\r\n\r\n")
            .await
            .unwrap();
        let mut head = Vec::new();
        s.read_to_end(&mut head).await.unwrap();
        assert!(
            head.starts_with(b"HTTP/1.0 200"),
            "{}",
            String::from_utf8_lossy(&head)
        );

        for stamp in jkbase_common::EDGE_STAMPED_HEADERS {
            for (method, path) in [
                ("GET", "/_jkbase/health"),
                ("GET", "/_jkbase/logs?since=0"),
                ("GET", "/_jkbase/wrong-passwords?since=0"),
                ("POST", "/_jkbase/sync"),
                ("POST", "/_jkbase/resync-clock"),
                ("POST", "/_jkbase/db/query"),
            ] {
                let uri = format!("{base}{path}");
                let st = call(host, method, &uri, &[(stamp, "203.0.113.7")]).await;
                assert_eq!(st, 404, "{stamp} on {path}");
            }
        }

        let tenant = serve_agent_with(&dir, None, None, true).await;
        assert_eq!(
            call(tenant, "GET", "/_jkbase/logs", &[("host", "x")]).await,
            404
        );
        assert_eq!(
            call(tenant, "GET", "/_jkbase/health", &[("host", "x")]).await,
            404
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fence touches only the control namespace: tenant paths pass whatever their
    /// headers, and a host POST to a tenant's own `/_jkbase/mail` route (unstamped, eth0)
    /// still falls through to the tenant routes.
    #[test]
    fn the_fence_is_scoped_to_the_control_namespace() {
        let mut stamped = hyper::HeaderMap::new();
        stamped.insert("x-forwarded-for", "203.0.113.7".parse().unwrap());
        let none = hyper::HeaderMap::new();
        assert!(!control_request_refused("/", false, &stamped));
        assert!(!control_request_refused(
            "/api/_jkbase/logs",
            false,
            &stamped
        ));
        assert!(!control_request_refused("/_jkbase/mail", false, &none));
        assert!(control_request_refused("/_jkbase/mail", false, &stamped));
        assert!(control_request_refused("/_jkbase/mail", true, &none));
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

    /// A route takes only the paths no deeper static site mounts: legacy folders keep their
    /// paths beside a catch-all `"/"` app, and a tie (a site at `/`) still goes to the route.
    /// The routes target functions that aren't deployed, because a missing function answers
    /// 404 without falling through to static — so a 404 here proves the ROUTE took the path.
    #[tokio::test]
    async fn a_deeper_site_beats_a_shallower_route_end_to_end() {
        let dir = std::env::temp_dir().join(format!("jkagent-route-site-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (site, file, body) in [
            ("games", "space/index.html", "GAMES"),
            ("old", "index.shtml", "OLD"),
            ("root", "index.html", "ROOT"),
            ("apidocs", "index.html", "APIDOCS"),
            ("fndocs", "index.html", "FNDOCS"),
        ] {
            let f = dir.join(format!("_site_{site}")).join(file);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, body).unwrap();
        }
        std::fs::write(
            dir.join("_sites.json"),
            r#"[
              {"name":"games","public":"g","spa":false,"prefix":"/games"},
              {"name":"old","public":"o","spa":false,"prefix":"/old/"},
              {"name":"root","public":"r","spa":false,"prefix":"/"},
              {"name":"apidocs","public":"a","spa":false,"prefix":"/api/docs"},
              {"name":"fndocs","public":"f","spa":false,"prefix":"/functions/docs"}
            ]"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("_routes.json"),
            r#"{"/": {"service":"function","name":"web"},
                "/api/*": {"service":"function","name":"api"}}"#,
        )
        .unwrap();
        let addr = serve_agent(&dir).await;
        for (path, want) in [
            ("/games/space/", (200, "GAMES")),
            ("/games/space/index.html", (200, "GAMES")),
            ("/old/", (200, "OLD")),
            ("/old", (301, "301 Moved Permanently")), // the site's own folder redirect
            ("/api/docs/", (200, "APIDOCS")),
            ("/functions/docs/", (200, "FNDOCS")),
            // The tie: `"/"` route vs the site at `/` — the route keeps it.
            ("/", (404, "not found")),
            ("/index.html", (404, "not found")),
            ("/wp-admin/", (404, "not found")),
            // Sites mount at segment boundaries, so these stay the route's.
            ("/gamesx", (404, "not found")),
            ("/oldies/", (404, "not found")),
            ("/api/x", (404, "not found")),
            ("/api/docsx", (404, "not found")),
            // Routes come before the legacy `/functions/{name}` route, so the `/` route takes
            // this; a deeper site (`/functions/docs`) still wins.
            ("/functions/hello", (404, "not found")),
        ] {
            assert_eq!(
                get(addr, None, path).await,
                (want.0, want.1.into()),
                "{path}"
            );
        }
        // On a host bound to `root`, that root site (depth 0) still loses to the `"/"` route,
        // while the deeper sites still mount beside it.
        let bound = Some("root");
        assert_eq!(get(addr, bound, "/").await, (404, "not found".into()));
        assert_eq!(
            get(addr, bound, "/games/space/").await,
            (200, "GAMES".into())
        );
        assert_eq!(get(addr, bound, "/old/").await, (200, "OLD".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two servers, each behind its own route: both answer, not just the first one started.
    #[tokio::test]
    async fn every_server_of_a_project_answers_its_route() {
        async fn server(body: &'static str) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let svc = service_fn(move |_| async move {
                        Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(
                            body,
                        ))))
                    });
                    tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), svc));
                }
            });
            port
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("_routes.json"),
            r#"{"/": {"service":"server","name":"web"},
                "/api/*": {"service":"server","name":"api"}}"#,
        )
        .unwrap();
        let containers = supervising(&[("web", server("WEB").await), ("api", server("API").await)]);
        let addr = serve_agent_of(dir.path(), containers, (None, None), true).await;
        assert_eq!(get(addr, None, "/").await, (200, "WEB".into()));
        assert_eq!(get(addr, None, "/api/x").await, (200, "API".into()));
    }
}

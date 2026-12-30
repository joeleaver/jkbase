use super::*;
use crate::container_supervisor::{ContainerSupervisor, test_support::supervising};
use crate::disk_check::DiskCheck;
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

mod disk;
mod hanging;
mod logs;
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
    let mut state = agent_state(serve_dir, containers);
    state.db_splice_secret = db_secrets.0.map(str::to_string);
    state.db_admin_token = db_secrets.1.map(str::to_string);
    serve_state(state, from_guest).await
}

fn agent_state(serve_dir: &Path, containers: ContainerSupervisor) -> AgentState {
    let log_sink = Arc::new(LogSink::new());
    let egress = function_egress::EgressContext::new(
        &jkbase_common::config::PlatformEgress::default(),
        log_sink.clone(),
    )
    .unwrap();
    AgentState {
        serve_dir: serve_dir.to_path_buf(),
        functions_dir: serve_dir.join("_functions"),
        functions_dir_exists: serve_dir.join("_functions").exists(),
        functions: FunctionRuntime::new(egress),
        containers: Arc::new(containers),
        log_sink,
        tables: load_tables(serve_dir),
        disk: DiskCheck::new(None),
        db_splice_secret: None,
        db_admin_token: None,
    }
}

async fn serve_state(state: AgentState, from_guest: bool) -> SocketAddr {
    let state = Arc::new(state);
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
                    Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(body))))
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

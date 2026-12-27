//! A site's own response headers, through the agent's real request handler.

use super::*;
use hyper::HeaderMap;

async fn fetch(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> (u16, HeaderMap) {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut req = Request::get(path).header("host", "a.jkbase.app");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = req.body(http_body_util::Empty::<Bytes>::new()).unwrap();
    let resp = sender.send_request(req).await.unwrap();
    (resp.status().as_u16(), resp.headers().clone())
}

fn names(h: &HeaderMap) -> Vec<&str> {
    let mut names: Vec<&str> = h.keys().map(|n| n.as_str()).collect();
    names.sort();
    names
}

const BASE: [&str; 7] = [
    "accept-ranges",
    "cache-control",
    "content-length",
    "content-type",
    "date",
    "etag",
    "last-modified",
];

#[tokio::test]
async fn every_static_answer_carries_the_sites_headers_and_no_other_site_does() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    for (file, body) in [
        ("_site_play/index.html", "PLAY"),
        ("_site_play/sub/index.html", "SUB"),
        ("_site_play/embed/a.js", "0123456789"),
        ("_site_plain/index.html", "PLAIN"),
        ("_site_plain/sub/index.html", "SUB"),
    ] {
        let f = dir.join(file);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, body).unwrap();
    }
    std::fs::write(
        dir.join("_sites.json"),
        r#"[{"name":"play","public":"p","spa":true,"prefix":"/play","headers":{
               "Cross-Origin-Opener-Policy":"same-origin",
               "/embed/*":{"Cross-Origin-Resource-Policy":"cross-origin"}}},
            {"name":"plain","public":"p","spa":true,"prefix":"/plain"}]"#,
    )
    .unwrap();
    let addr = serve_agent(dir).await;
    let js = "/play/embed/a.js";
    let etag = fetch(addr, js, &[]).await.1["etag"].clone();
    let etag = etag.to_str().unwrap();

    for (path, conds, status) in [
        ("/play/", &[][..], 200),
        ("/play/some/route", &[], 200), // the SPA page
        ("/play/sub", &[], 301),
        ("/play/missing.js", &[], 404),
        (js, &[], 200),
        (js, &[("range", "bytes=0-3")], 206),
        (js, &[("range", "bytes=99-")], 416),
        (js, &[("if-none-match", etag)], 304),
    ] {
        let (got, h) = fetch(addr, path, conds).await;
        assert_eq!(got, status, "{path}");
        assert_eq!(h["cross-origin-opener-policy"], "same-origin", "{path}");
        assert_eq!(
            h.contains_key("cross-origin-resource-policy"),
            path == js,
            "{path}"
        );
    }

    // A site without the setting: exactly the headers it always had.
    let (_, h) = fetch(addr, "/plain/", &[]).await;
    assert_eq!(names(&h), BASE);
    let (_, h) = fetch(addr, "/plain/missing.js", &[]).await;
    assert_eq!(names(&h), ["content-length", "date"]);
    let (_, h) = fetch(addr, "/plain/sub", &[]).await;
    assert_eq!(
        names(&h),
        [
            "cache-control",
            "content-length",
            "content-type",
            "date",
            "location"
        ]
    );
}

/// `[hosting.headers]` arrive as a `default` site without a folder, for the root's own files.
#[tokio::test]
async fn hosting_headers_apply_to_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("index.html"), "ROOT").unwrap();
    let (status, h) = fetch(serve_agent(dir).await, "/", &[]).await;
    assert_eq!((status, names(&h)), (200, BASE.to_vec()));
    let cfg = jkbase_common::config::ProjectConfig::parse(
        "[hosting]\npublic = \"p\"\n[hosting.headers]\nX-A = \"1\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("_sites.json"), cfg.sites_json().unwrap()).unwrap();
    let addr = serve_agent(dir).await;
    for path in ["/", "/route"] {
        let (status, h) = fetch(addr, path, &[]).await;
        assert_eq!((status, &h["x-a"]), (200, &"1".parse().unwrap()), "{path}");
    }
    assert_eq!(fetch(addr, "/_sites.json", &[]).await.0, 404);
}

/// On a bound host the root site's paths are the whole address, and a site mounted beside it
/// keeps its prefix. As the edge's own test of the same table (`edge/tests/resolve_tests.rs`).
#[tokio::test]
async fn on_a_bound_host_paths_are_below_each_sites_mount() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    for site in ["play", "studio", "docs"] {
        std::fs::create_dir(dir.join(format!("_site_{site}"))).unwrap();
        std::fs::write(dir.join(format!("_site_{site}/index.html")), site).unwrap();
    }
    std::fs::write(
        dir.join("_sites.json"),
        r#"[{"name":"play","public":"p","spa":true,"prefix":"/play","domain":"app","headers":{
               "X-Site":"play","/embed/*":{"X-Embed":"1"}}},
            {"name":"studio","public":"s","spa":true,"prefix":"/","domain":"app","headers":{
               "X-Site":"studio","/embed/*":{"X-Embed":"2"},"/play/embed/*":{"X-Embed":"never"}}},
            {"name":"docs","public":"d","spa":true,"prefix":"/docs","domain":"docs.example.com",
               "headers":{"X-Site":"docs","/embed/*":{"X-Embed":"3"}}}]"#,
    )
    .unwrap();
    let addr = serve_agent(dir).await;
    for (host_site, path, site, embed) in [
        ("studio", "/play/embed/x", "play", Some("1")),
        ("studio", "/play/", "play", None),
        ("studio", "/embed/x", "studio", Some("2")),
        ("studio", "/docs/embed/x", "studio", None), // docs isn't on this host
        ("docs", "/embed/x", "docs", Some("3")),     // and is the root of its own
        ("docs", "/docs/embed/x", "docs", None),
    ] {
        let (_, h) = fetch(addr, path, &[("x-jkbase-site", host_site)]).await;
        assert_eq!(h["x-site"], site, "{host_site} {path}");
        let got = h.get("x-embed").map(|v| v.to_str().unwrap());
        assert_eq!(got, embed, "{host_site} {path}");
    }
}

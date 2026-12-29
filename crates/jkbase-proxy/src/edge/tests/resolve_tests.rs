use super::*;
use hyper::StatusCode;
use jkbase_routing::VmReason;

const SITES: &str =
    r#"[{"name":"docs","public":"docs","spa":false,"prefix":"/docs","domain":null}]"#;

#[test]
fn serves_a_file_with_the_agents_headers_and_its_own_validators() {
    let h = Hosting::new("file");
    let t = h.tree("app", 3);
    write(&t.join("index.html"), b"<h1>hi</h1>");
    write(&t.join("app-8f3a2b1c.js"), b"js");

    let a = answer(run(&h, "app", 3, &get("/")));
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(a.headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(a.headers["cache-control"], "no-cache");
    assert_eq!(a.headers["accept-ranges"], "bytes");
    assert_eq!(a.headers["content-length"], "11");
    assert_eq!(a.headers["last-modified"], "Tue, 14 Nov 2023 22:13:20 GMT");
    let etag = a.headers["etag"].to_str().unwrap().to_string();
    assert!(etag.starts_with("\"0123456789abcdef-b-"), "{etag}");
    assert_eq!(body(a), b"<h1>hi</h1>");

    let a = answer(run(&h, "app", 3, &get("/app-8f3a2b1c.js")));
    assert_eq!(
        a.headers["cache-control"],
        "public, max-age=31536000, immutable"
    );

    // Its own validator gives a 304; HEAD keeps the length and drops the body.
    let a = answer(run(
        &h,
        "app",
        3,
        &request("GET", "/", &[("if-none-match", &etag)], None),
    ));
    assert_eq!(a.status, StatusCode::NOT_MODIFIED);
    assert!(
        a.headers.get("content-length").is_none(),
        "a 304 has no length"
    );
    assert!(body(a).is_empty());
    // Also with a range, which a matching validator wins over; one that doesn't match (the VM's,
    // from before the edge served this project) leaves the range in force.
    for (tag, status) in [(etag.as_str(), 304), ("\"vm-etag\"", 206)] {
        let headers = [("if-none-match", tag), ("range", "bytes=0-3")];
        let a = answer(run(&h, "app", 3, &request("GET", "/", &headers, None)));
        assert_eq!(a.status.as_u16(), status, "{tag}");
        assert_eq!(a.headers["etag"], etag.as_str());
    }
    // A date after the activation time is a 304; one in the future is ignored (RFC 9110
    // §13.1.3), whatever the tenant's Last-Modified.
    let ims = |date: &str| {
        answer(run(
            &h,
            "app",
            3,
            &request("GET", "/", &[("if-modified-since", date)], None),
        ))
        .status
    };
    assert_eq!(
        ims("Wed, 15 Nov 2023 00:00:00 GMT"),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(ims("Fri, 01 Jan 9999 00:00:00 GMT"), StatusCode::OK);
    let a = answer(run(&h, "app", 3, &request("HEAD", "/", &[], None)));
    assert_eq!(a.headers["content-length"], "11");
    assert!(body(a).is_empty());
}

#[test]
fn ranges_follow_the_shared_policy() {
    let h = Hosting::new("range");
    let t = h.tree("app", 1);
    write(&t.join("data.bin"), b"0123456789");
    let ranged =
        |hdrs: &[(&str, &str)]| answer(run(&h, "app", 1, &request("GET", "/data.bin", hdrs, None)));

    let a = ranged(&[("range", "bytes=2-5")]);
    assert_eq!(a.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(a.headers["content-range"], "bytes 2-5/10");
    assert_eq!(body(a), b"2345");

    let a = ranged(&[("range", "bytes=100-")]);
    assert_eq!(a.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(a.headers["content-range"], "bytes */10");

    // An If-Range naming another version gets the whole file.
    let a = ranged(&[("range", "bytes=2-5"), ("if-range", "\"stale\"")]);
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(body(a), b"0123456789");
}

#[test]
fn dot_segments_never_climb_out() {
    let h = Hosting::new("dots");
    let t = h.tree("app", 1);
    write(&t.join("index.html"), b"app");
    // Another tenant's tree beside it.
    write(&h.tree("victim", 1).join("secret.txt"), b"secret");

    for path in [
        "/../../victim/deployments/v1/secret.txt",
        "/%2e%2e/%2e%2e/victim/deployments/v1/secret.txt",
        "/a/../../secret.txt",
    ] {
        let a = answer(run(&h, "app", 1, &get(path)));
        assert_eq!(a.status, StatusCode::NOT_FOUND, "{path}");
    }
    // An encoded slash is malformed, never a separator: the root's SPA page, as in the VM,
    // or a 400 where there is none.
    let a = answer(run(&h, "app", 1, &get("/..%2f..%2fvictim")));
    assert_eq!(body(a), b"app");
    h.tree("bare", 1);
    let a = answer(run(&h, "bare", 1, &get("/..%2f..%2fvictim")));
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
}

#[test]
fn a_symlink_anywhere_goes_to_the_vm() {
    let h = Hosting::new("symlink");
    let t = h.tree("app", 1);
    write(&t.join("index.html"), b"app");
    let victim = h.tree("victim", 1);
    write(&victim.join("secret.txt"), b"secret");
    std::os::unix::fs::symlink(victim.join("secret.txt"), t.join("leak.txt")).unwrap();
    std::os::unix::fs::symlink(&victim, t.join("dir")).unwrap();
    std::os::unix::fs::symlink("index.html", t.join("inside.html")).unwrap();

    for path in ["/leak.txt", "/dir/secret.txt", "/inside.html", "/dir/"] {
        assert_eq!(
            declined(run(&h, "app", 1, &get(path))),
            Declined::Unsure,
            "{path}"
        );
    }
}

#[test]
fn a_symlinked_site_folder_or_table_goes_to_the_vm() {
    let h = Hosting::new("site-link");
    let t = h.tree("app", 1);
    let victim = h.tree("victim", 1);
    write(&victim.join("index.html"), b"secret");
    write(&t.join("_sites.json"), SITES.as_bytes());
    std::os::unix::fs::symlink(&victim, t.join("_site_docs")).unwrap();
    assert_eq!(
        declined(run(&h, "app", 1, &get("/docs/"))),
        Declined::Tables
    );

    let t2 = h.tree("app2", 1);
    write(&victim.join("_sites.json"), SITES.as_bytes());
    std::os::unix::fs::symlink(victim.join("_sites.json"), t2.join("_sites.json")).unwrap();
    assert_eq!(declined(run(&h, "app2", 1, &get("/"))), Declined::Tables);
}

#[test]
fn a_missing_version_or_bad_project_id_goes_to_the_vm() {
    let h = Hosting::new("missing");
    write(&h.tree("app", 1).join("index.html"), b"v1");
    assert_eq!(declined(run(&h, "app", 2, &get("/"))), Declined::NoTree);
    assert_eq!(declined(run(&h, "nobody", 1, &get("/"))), Declined::NoTree);
    for id in ["..", ".", "", "a/b"] {
        assert_eq!(
            declined(run(&h, id, 1, &get("/"))),
            Declined::NoTree,
            "{id:?}"
        );
    }
    // A symlinked version folder is not followed either.
    let v1 = h.dir.join("app/deployments/v1");
    std::os::unix::fs::symlink(&v1, h.dir.join("app/deployments/v7")).unwrap();
    assert_eq!(declined(run(&h, "app", 7, &get("/"))), Declined::NoTree);
}

#[test]
fn the_version_table_not_live_picks_the_tree() {
    let h = Hosting::new("version");
    write(&h.tree("app", 1).join("index.html"), b"one");
    write(&h.tree("app", 2).join("index.html"), b"two");
    std::os::unix::fs::symlink(h.dir.join("app/deployments/v2"), h.dir.join("app/live")).unwrap();
    assert_eq!(body(answer(run(&h, "app", 1, &get("/")))), b"one");
    assert_eq!(body(answer(run(&h, "app", 2, &get("/")))), b"two");
}

#[test]
fn platform_files_at_the_root_are_never_served() {
    let h = Hosting::new("internal");
    let t = h.tree("app", 1);
    write(&t.join("_servers/api.json"), br#"{"env":{"SECRET":"x"}}"#);
    write(&t.join("_layerpaths.json"), b"[]");
    for path in ["/_servers/api.json", "/_layerpaths.json", "/_servers/"] {
        let a = answer(run(&h, "app", 1, &get(path)));
        assert_eq!(a.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[test]
fn a_fifo_is_missing_and_never_opened_for_reading() {
    let h = Hosting::new("fifo");
    let t = h.tree("app", 1);
    let fifo = std::ffi::CString::new(t.join("pipe").as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
    // Opening a FIFO for reading with no writer would block; this returns at once.
    let a = answer(run(&h, "app", 1, &get("/pipe")));
    assert_eq!(a.status, StatusCode::NOT_FOUND);
}

#[test]
fn routing_matches_the_agent() {
    let h = Hosting::new("routing");
    let t = h.tree("app", 1);
    write(&t.join("_sites.json"), SITES.as_bytes());
    write(
        &t.join("_routes.json"),
        br#"{"/":{"service":"server","name":"api"}}"#,
    );
    write(&t.join("_site_docs/index.html"), b"docs");
    write(&t.join("_site_docs/guide/index.html"), b"guide");

    // A server at `/` takes everything but the deeper site.
    assert_eq!(
        declined(run(&h, "app", 1, &get("/anything"))),
        Declined::Routing(VmReason::Server)
    );
    assert_eq!(body(answer(run(&h, "app", 1, &get("/docs/")))), b"docs");
    // A folder without its slash redirects, relative to the client's URL.
    let a = answer(run(&h, "app", 1, &get("/docs/guide?x=1")));
    assert_eq!(a.status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(a.headers["location"], "./guide/?x=1");
    // Methods and upgrades go to the VM.
    assert_eq!(
        declined(run(&h, "app", 1, &request("POST", "/docs/", &[], None))),
        Declined::Routing(VmReason::Method)
    );
}

#[test]
fn a_refused_table_goes_to_the_vm_and_a_missing_site_folder_is_dropped() {
    let h = Hosting::new("tables");
    let t = h.tree("app", 1);
    write(
        &t.join("_sites.json"),
        br#"[{"name":"../x","public":"x","spa":false,"prefix":"/x","domain":null}]"#,
    );
    assert_eq!(declined(run(&h, "app", 1, &get("/x/"))), Declined::Tables);

    // `docs` declared but its folder absent: the root answers `/docs/…`, as in the VM.
    let t = h.tree("app", 2);
    write(&t.join("_sites.json"), SITES.as_bytes());
    write(&t.join("docs/index.html"), b"root copy");
    assert_eq!(
        body(answer(run(&h, "app", 2, &get("/docs/")))),
        b"root copy"
    );
}

#[test]
fn spa_sites_fall_back_to_their_index_but_assets_404() {
    let h = Hosting::new("spa");
    let t = h.tree("app", 1);
    write(
        &t.join("_sites.json"),
        br#"[{"name":"web","public":"w","spa":true,"prefix":"/","domain":null}]"#,
    );
    write(&t.join("_site_web/index.html"), b"spa");
    let a = answer(run(
        &h,
        "app",
        1,
        &request("GET", "/some/route", &[("range", "bytes=0-0")], None),
    ));
    assert_eq!(a.status, StatusCode::OK, "the SPA page ignores ranges");
    assert_eq!(body(a), b"spa");
    let a = answer(run(&h, "app", 1, &get("/missing.js")));
    assert_eq!(a.status, StatusCode::NOT_FOUND);
}

fn names(a: &EdgeAnswer) -> Vec<&str> {
    let mut names: Vec<&str> = a.headers.keys().map(|n| n.as_str()).collect();
    names.sort();
    names
}

const BASE: [&str; 6] = [
    "accept-ranges",
    "cache-control",
    "content-length",
    "content-type",
    "etag",
    "last-modified",
];

/// As the agent's own test of the same table (`http/tests/site_headers.rs`).
#[test]
fn every_answer_carries_the_sites_headers_and_no_other_site_does() {
    let h = Hosting::new("site-headers");
    let t = h.tree("app", 1);
    write(&t.join("_site_play/index.html"), b"PLAY");
    write(&t.join("_site_play/sub/index.html"), b"SUB");
    write(&t.join("_site_play/embed/a.js"), b"0123456789");
    write(&t.join("_site_plain/index.html"), b"PLAIN");
    write(&t.join("_site_plain/sub/index.html"), b"SUB");
    write(
        &t.join("_sites.json"),
        br#"[{"name":"play","public":"p","spa":true,"prefix":"/play","headers":{
               "Cross-Origin-Opener-Policy":"same-origin",
               "/embed/*":{"Cross-Origin-Resource-Policy":"cross-origin"}}},
            {"name":"plain","public":"p","spa":true,"prefix":"/plain"}]"#,
    );
    let js = "/play/embed/a.js";
    let etag = answer(run(&h, "app", 1, &get(js))).headers["etag"].clone();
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
        let a = answer(run(&h, "app", 1, &request("GET", path, conds, None)));
        assert_eq!(a.status, status, "{path}");
        assert_eq!(
            a.headers["cross-origin-opener-policy"], "same-origin",
            "{path}"
        );
        assert_eq!(
            a.headers.contains_key("cross-origin-resource-policy"),
            path == js,
            "{path}"
        );
    }

    // A site without the setting: exactly the headers it always had.
    let plain = |path: &str| answer(run(&h, "app", 1, &get(path)));
    assert_eq!(names(&plain("/plain/")), BASE);
    assert_eq!(names(&plain("/plain/missing.js")), ["content-length"]);
    assert_eq!(
        names(&plain("/plain/sub")),
        [
            "cache-control",
            "content-length",
            "content-type",
            "location"
        ]
    );
}

#[test]
fn hosting_headers_apply_to_the_root_and_bad_ones_leave_it_to_the_vm() {
    let h = Hosting::new("root-headers");
    let t = h.tree("app", 1);
    write(&t.join("index.html"), b"ROOT");
    assert_eq!(names(&answer(run(&h, "app", 1, &get("/")))), BASE);
    let cfg = jkbase_common::config::ProjectConfig::parse(
        "[hosting]\npublic = \"p\"\n[hosting.headers]\nX-A = \"1\"\n",
    )
    .unwrap();
    write(&t.join("_sites.json"), cfg.sites_json().unwrap().as_bytes());
    assert_eq!(
        answer(run(&h, "app", 1, &get("/route"))).headers["x-a"],
        "1"
    );

    for bad in [r#"{"Set-Cookie":"a=b"}"#, r#"{"X-A":"a\r\nX-B: c"}"#, "7"] {
        let table = format!(
            r#"[{{"name":"default","public":".","spa":true,"prefix":"/","headers":{bad}}}]"#
        );
        write(&t.join("_sites.json"), table.as_bytes());
        assert_eq!(
            declined(run(&h, "app", 1, &get("/"))),
            Declined::Tables,
            "{bad}"
        );
    }
}

/// As the agent's own test of the same table (`http/tests/site_headers.rs`).
#[test]
fn on_a_bound_host_paths_are_below_each_sites_mount() {
    let h = Hosting::new("bound-headers");
    let t = h.tree("app", 1);
    for site in ["play", "studio", "docs"] {
        write(&t.join(format!("_site_{site}/index.html")), site.as_bytes());
    }
    write(
        &t.join("_sites.json"),
        br#"[{"name":"play","public":"p","spa":true,"prefix":"/play","domain":"app","headers":{
               "X-Site":"play","/embed/*":{"X-Embed":"1"}}},
            {"name":"studio","public":"s","spa":true,"prefix":"/","domain":"app","headers":{
               "X-Site":"studio","/embed/*":{"X-Embed":"2"},"/play/embed/*":{"X-Embed":"never"}}},
            {"name":"docs","public":"d","spa":true,"prefix":"/docs","domain":"docs.example.com",
               "headers":{"X-Site":"docs","/embed/*":{"X-Embed":"3"}}}]"#,
    );
    for (host_site, path, site, embed) in [
        ("studio", "/play/embed/x", "play", Some("1")),
        ("studio", "/play/", "play", None),
        ("studio", "/embed/x", "studio", Some("2")),
        ("studio", "/docs/embed/x", "studio", None), // docs isn't on this host
        ("docs", "/embed/x", "docs", Some("3")),     // and is the root of its own
        ("docs", "/docs/embed/x", "docs", None),
    ] {
        let a = answer(run(
            &h,
            "app",
            1,
            &request("GET", path, &[], Some(host_site)),
        ));
        assert_eq!(a.headers["x-site"], site, "{host_site} {path}");
        let got = a.headers.get("x-embed").map(|v| v.to_str().unwrap());
        assert_eq!(got, embed, "{host_site} {path}");
    }
}

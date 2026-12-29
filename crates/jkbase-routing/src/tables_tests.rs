use super::*;

#[test]
fn route_config_maps_kinds_and_drops_unknown() {
    // server + function are typed; an unknown service is dropped (fail-closed), never
    // silently treated as a server.
    let routes = parse_routes(
        br#"{
          "/api": {"service":"function","name":"api"},
          "/":    {"service":"server","name":"web"},
          "/x":   {"service":"bogus","name":"x"}
        }"#,
    )
    .unwrap();
    assert_eq!(routes.len(), 2, "the unknown-service route must be dropped");
    let api = routes.iter().find(|r| r.prefix == "/api").unwrap();
    assert_eq!(api.kind, RouteKind::Function);
    assert_eq!(api.name, "api");
    let web = routes.iter().find(|r| r.prefix == "/").unwrap();
    assert_eq!(web.kind, RouteKind::Server);
    assert!(!routes.iter().any(|r| r.prefix == "/x"));
}

/// Overlapping route prefixes resolve to the most specific one, whatever order the
/// unordered `_routes.json` map parses in.
#[test]
fn routes_are_ordered_longest_prefix_first() {
    let routes = parse_routes(
        br#"{
          "/*":             {"service":"server","name":"web"},
          "/api/*":         {"service":"server","name":"accounts"},
          "/api/projects/*":{"service":"server","name":"store"},
          "/api":           {"service":"server","name":"bare"},
          "/":              {"service":"server","name":"root"}
        }"#,
    )
    .unwrap();
    let order: Vec<&str> = routes.iter().map(|r| r.prefix.as_str()).collect();
    assert_eq!(order, ["/api/projects/*", "/api/*", "/api", "/", "/*"]);
    let first = |path: &str| {
        routes
            .iter()
            .find(|r| path.starts_with(r.prefix.trim_end_matches('*')))
            .map(|r| r.name.as_str())
    };
    assert_eq!(first("/api/projects/7"), Some("store"));
    assert_eq!(first("/api/me"), Some("accounts"));
    assert_eq!(first("/index.html"), Some("root"));
}

/// The `_sites.json` the server writes (`ProjectConfig::sites_json`) parses back whole.
#[test]
fn sites_written_by_a_real_deploy_parse() {
    let cfg = jkbase_common::config::ProjectConfig::parse(
        r#"
        [sites.studio]
        public = "dist"
        spa = true
        domain = "playweft.com"
        [sites.play]
        public = "play"
        prefix = "/play"
        [sites._legacy-2]
        public = "old"
        prefix = "/old/"
        "#,
    )
    .unwrap();
    let json = cfg.sites_json().unwrap();
    let mut sites = parse_sites(json.as_bytes()).unwrap();
    sites.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<&str> = sites.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["_legacy-2", "play", "studio"]);
    let studio = &sites[2];
    assert!(studio.spa);
    assert_eq!(studio.prefix, "/");
    assert_eq!(studio.domain.as_deref(), Some("playweft.com"));
    assert_eq!(sites[1].dir_name(), "_site_play");
}

/// A site name must be one plain path component: anything that could make `_site_<name>`
/// climb, nest, or end early refuses the WHOLE table, never just the entry.
#[test]
fn hostile_site_names_refuse_the_table() {
    for name in [
        "",
        "..",
        ".",
        "a/b",
        "/../../victim/live",
        "../victim",
        "x\u{0}y",
        "a\\b",
        "a.b",
        "caf\u{e9}",
        "a b",
        "%2e%2e",
        "~root",
        &"a".repeat(MAX_SITE_NAME + 1),
    ] {
        let json = serde_json::json!([
            {"name": "ok", "public": ".", "spa": false, "prefix": "/"},
            {"name": name, "public": ".", "spa": false, "prefix": "/x"},
        ])
        .to_string();
        assert_eq!(
            parse_sites(json.as_bytes()),
            Err(TableError::BadSiteName(name.to_string())),
            "{name:?}"
        );
    }
    for name in [
        "a",
        "default",
        "my-site_2",
        "_x",
        &"a".repeat(MAX_SITE_NAME),
    ] {
        assert!(site_name_ok(name), "{name:?}");
    }
}

#[test]
fn oversized_or_crowded_tables_are_refused() {
    let big = vec![b' '; MAX_TABLE_BYTES + 1];
    assert_eq!(parse_sites(&big), Err(TableError::TooLarge));
    assert_eq!(parse_routes(&big), Err(TableError::TooLarge));

    let sites: Vec<_> = (0..=MAX_SITES)
        .map(|i| {
            let (name, prefix) = (format!("s{i}"), format!("/s{i}"));
            serde_json::json!({"name": name, "public": ".", "spa": false, "prefix": prefix})
        })
        .collect();
    let json = serde_json::to_vec(&sites).unwrap();
    assert_eq!(
        parse_sites(&json),
        Err(TableError::TooManyEntries {
            found: MAX_SITES + 1,
            max: MAX_SITES
        })
    );

    let routes: serde_json::Map<_, _> = (0..=MAX_ROUTES)
        .map(|i| {
            (
                format!("/r{i}"),
                serde_json::json!({"service": "server", "name": "web"}),
            )
        })
        .collect();
    let json = serde_json::to_vec(&routes).unwrap();
    assert_eq!(
        parse_routes(&json),
        Err(TableError::TooManyEntries {
            found: MAX_ROUTES + 1,
            max: MAX_ROUTES
        })
    );

    // At the limit is fine.
    let at_limit: Vec<_> = sites[..MAX_SITES].to_vec();
    assert_eq!(
        parse_sites(&serde_json::to_vec(&at_limit).unwrap())
            .unwrap()
            .len(),
        MAX_SITES
    );
}

#[test]
fn malformed_tables_are_refused() {
    for bad in [&b""[..], b"null", b"{}", b"[{\"name\":\"a\"}]", b"\xff\xfe"] {
        assert_eq!(parse_sites(bad), Err(TableError::Malformed), "{bad:?}");
    }
    for bad in [
        &b""[..],
        b"[]",
        b"{\"/\": \"web\"}",
        b"{\"/\": {\"name\": \"web\"}}",
    ] {
        assert_eq!(parse_routes(bad), Err(TableError::Malformed), "{bad:?}");
    }
}

/// What the strict rules refuse, the in-VM parsers still accept exactly as the agent did
/// before the rules existed — so a deployment already live keeps serving every site.
#[test]
fn the_in_vm_parsers_accept_what_went_live_before_the_limits() {
    let sites: Vec<_> = (0..=MAX_SITES)
        .map(|i| {
            let (name, prefix) = (format!("docs.v{i}"), format!("/s{i}"));
            serde_json::json!({"name": name, "public": ".", "spa": false, "prefix": prefix})
        })
        .collect();
    let mut json = serde_json::to_vec(&sites).unwrap();
    // Padding past the byte limit too.
    json.extend(std::iter::repeat_n(b' ', MAX_TABLE_BYTES));
    assert!(parse_sites(&json).is_err());
    let parsed = parse_sites_in_vm(&json).unwrap();
    assert_eq!(parsed.len(), MAX_SITES + 1);
    assert_eq!(parsed[0].dir_name(), "_site_docs.v0");

    let routes: serde_json::Map<_, _> = (0..=MAX_ROUTES)
        .map(|i| {
            (
                format!("/r{i}"),
                serde_json::json!({"service": "server", "name": "web"}),
            )
        })
        .collect();
    let json = serde_json::to_vec(&routes).unwrap();
    assert!(parse_routes(&json).is_err());
    assert_eq!(parse_routes_in_vm(&json).unwrap().len(), MAX_ROUTES + 1);

    // Malformed is still malformed.
    assert_eq!(parse_sites_in_vm(b"{}"), Err(TableError::Malformed));
    assert_eq!(parse_routes_in_vm(b"[]"), Err(TableError::Malformed));
}

/// `Tables::parse` reports a refusal as a refusal — an edge caller must never read it as a
/// deployment with no sites.
#[test]
fn a_refused_table_is_not_an_empty_one() {
    let routes = br#"{"/api": {"service":"server","name":"api"}}"#;
    let ok = br#"[{"name":"www","public":".","spa":false,"prefix":"/"}]"#;
    let bad = br#"[{"name":"docs.v2","public":".","spa":false,"prefix":"/"}]"#;
    let t = Tables::parse(Some(routes), Some(ok)).unwrap();
    assert_eq!((t.routes.len(), t.sites.len()), (1, 1));
    let t = Tables::parse(None, None).unwrap();
    assert!(t.routes.is_empty() && t.sites.is_empty());
    assert_eq!(
        Tables::parse(Some(routes), Some(bad)).unwrap_err(),
        TableError::BadSiteName("docs.v2".into())
    );
    assert_eq!(
        Tables::parse(Some(b"[]"), Some(ok)).unwrap_err(),
        TableError::Malformed
    );
}

const BARE: &str = r#"{"name":"a","public":".","spa":true,"prefix":"/a"}"#;

/// Headers as a manifest writes them arrive whole, whether the site is a `[sites.*]` or
/// `[hosting]`; a manifest without any writes the table it always has.
#[test]
fn a_manifests_headers_reach_the_tables() {
    let json = |toml: &str| {
        jkbase_common::config::ProjectConfig::parse(toml)
            .unwrap()
            .sites_json()
    };
    let headers = r#""X-A" = "1""#;
    let site = json(&format!(
        "[sites.a]\npublic = \"p\"\n[sites.a.headers]\n{headers}"
    ))
    .unwrap();
    let sites = parse_sites(site.as_bytes()).unwrap();
    assert_eq!(sites[0].headers.for_path("/x"), [("x-a", "1")]);
    assert_eq!(parse_sites_in_vm(site.as_bytes()).unwrap(), sites);

    let hosting = json(&format!(
        "[hosting]\npublic = \"p\"\n[hosting.headers]\n{headers}"
    ))
    .unwrap();
    let mut tables = Tables::parse(None, Some(hosting.as_bytes())).unwrap();
    // Its files are the root, not `_site_default/`.
    tables.retain_sites(|_| Ok::<_, ()>(false)).unwrap();
    assert!(tables.sites.is_empty());
    assert_eq!(tables.root_headers.for_path("/x"), [("x-a", "1")]);

    assert_eq!(json("[hosting]\npublic = \"p\"\n"), None);
    assert!(
        !json("[sites.a]\npublic = \"p\"\n")
            .unwrap()
            .contains("headers")
    );
}

/// Only the default site lends its headers to the root, and only without a folder of its own.
#[test]
fn a_dropped_sites_headers_reach_the_root_only_from_the_default_site() {
    let table = r#"[
        {"name":"default","public":".","spa":true,"prefix":"/","headers":{"X-A":"default"}},
        {"name":"other","public":".","spa":true,"prefix":"/o","headers":{"X-A":"other"}}]"#;
    let load = |has: &[&str]| {
        let mut t = Tables::parse(None, Some(table.as_bytes())).unwrap();
        t.retain_sites(|s| Ok::<_, ()>(has.contains(&s.name.as_str())))
            .unwrap();
        t
    };
    assert_eq!(load(&[]).root_headers.for_path("/"), [("x-a", "default")]);
    assert_eq!(
        load(&["other"]).root_headers.for_path("/"),
        [("x-a", "default")]
    );
    assert!(load(&["default"]).root_headers.for_path("/").is_empty());
}

/// The host refuses a table whose headers break the rules; the agent serves the site without
/// them, and the other sites untouched.
#[test]
fn bad_headers_are_refused_by_the_host_and_left_out_in_the_vm() {
    for bad in [
        r#"{"Set-Cookie":"a=b"}"#,
        r#"{"X-A":"a\r\nX-B: c"}"#,
        r#"{"X-A":1}"#,
        r#"{"/a":{"X-A":["x"]}}"#,
        r#"["X-A"]"#,
        "7",
        "null",
    ] {
        let table = format!(
            r#"[{{"name":"b","public":".","spa":false,"prefix":"/b","headers":{bad}}},{BARE}]"#
        );
        assert!(
            matches!(
                parse_sites(table.as_bytes()),
                Err(TableError::BadHeaders { .. } | TableError::Malformed)
            ),
            "{bad}"
        );
        let sites = parse_sites_in_vm(table.as_bytes()).unwrap();
        assert_eq!(sites.len(), 2, "{bad}");
        assert!(sites.iter().all(|s| s.headers == HeaderRules::default()));
    }
    let table = r#"[{"name":"b","public":".","spa":false,"prefix":"/b","headers":{"ETag":"x"}}]"#;
    let why = parse_sites(table.as_bytes()).unwrap_err().to_string();
    assert!(why.contains("\"b\"") && why.contains("ETag"), "{why}");
}

/// Reading past bad headers forgives nothing else: a table that was malformed before stays so.
#[test]
fn only_headers_are_forgiven_in_the_vm() {
    for site in [
        r#"{"name":"a","name":"b","public":".","spa":true,"prefix":"/","headers":7}"#,
        r#"{"name":"a","spa":true,"prefix":"/","headers":7}"#,
        r#"{"name":"a","public":".","spa":"yes","prefix":"/","headers":7}"#,
    ] {
        assert_eq!(
            parse_sites_in_vm(format!("[{site}]").as_bytes()).unwrap_err(),
            TableError::Malformed,
            "{site}"
        );
    }
}

/// The edge keeps the parsed table, so all sites together are bounded too, whatever the
/// headers are made of.
#[test]
fn headers_are_bounded_over_the_whole_table() {
    let table = |sites: usize, headers: &str| {
        let sites: Vec<String> = (0..sites)
            .map(|i| {
                format!(
                    r#"{{"name":"s{i}","public":".","spa":true,"prefix":"/{i}","headers":{{{headers}}}}}"#
                )
            })
            .collect();
        format!("[{}]", sites.join(","))
    };
    let list =
        |n: usize, entry: &dyn Fn(usize) -> String| (0..n).map(entry).collect::<Vec<_>>().join(",");
    let deep = "/a".repeat(2000);
    for (headers, entries, bytes) in [
        (list(64, &|i| format!(r#""X-{i:02}":"1""#)), 64, 64 * 5),
        // Paths cost as much as headers, with any in them or not.
        (list(32, &|i| format!(r#""/{i:02}":{{}}"#)), 32, 32 * 3),
        (format!(r#""{deep}":{{}}"#), 1, 4000),
        (format!(r#""{deep}":{{"X-A":"1"}}"#), 2, 4004),
        (format!(r#""X-A":"{}""#, "v".repeat(4000)), 1, 4003),
    ] {
        let most = (MAX_TABLE_HEADERS / entries).min(MAX_TABLE_HEADER_BYTES / bytes);
        let sites = parse_sites(table(most, &headers).as_bytes()).unwrap();
        assert_eq!(sites.len(), most);
        let over = table(most + 1, &headers);
        assert_eq!(
            parse_sites(over.as_bytes()).unwrap_err(),
            TableError::TooManyHeaders {
                entries: entries * (most + 1),
                bytes: bytes * (most + 1)
            }
        );
        // Only the shared host needs that bound.
        assert_eq!(parse_sites_in_vm(over.as_bytes()).unwrap().len(), most + 1);
    }
}

/// What a decision compares for each request is bounded, for the edge; the VM takes it as before.
#[test]
fn long_prefixes_and_domains_are_refused_by_the_host() {
    let site = |prefix: &str, domain: &str| {
        format!(
            r#"[{{"name":"a","public":"","spa":false,"prefix":"{prefix}","domain":"{domain}"}}]"#
        )
    };
    let too_long = |r: Result<(), TableError>| matches!(r, Err(TableError::TooLong { .. }));
    let sites = |json: &str| parse_sites(json.as_bytes()).map(drop);
    let (prefix, domain) = ("/".repeat(MAX_PREFIX), "d".repeat(MAX_DOMAIN));
    assert_eq!(sites(&site(&prefix, &domain)), Ok(()));
    for json in [
        site(&format!("{prefix}/"), "d"),
        site("/", &format!("{domain}d")),
    ] {
        assert!(too_long(sites(&json)));
        assert!(parse_sites_in_vm(json.as_bytes()).is_ok());
    }
    let route = |prefix: &str| format!(r#"{{"{prefix}":{{"service":"server","name":"w"}}}}"#);
    assert!(parse_routes(route(&prefix).as_bytes()).is_ok());
    let long = route(&format!("{prefix}*"));
    assert!(too_long(parse_routes(long.as_bytes()).map(drop)));
    assert!(parse_routes_in_vm(long.as_bytes()).is_ok());
}

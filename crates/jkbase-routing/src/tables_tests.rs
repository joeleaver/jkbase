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
    assert_eq!(parse_sites(&json), Err(TableError::TooManyEntries));

    let routes: serde_json::Map<_, _> = (0..=MAX_ROUTES)
        .map(|i| {
            (
                format!("/r{i}"),
                serde_json::json!({"service": "server", "name": "web"}),
            )
        })
        .collect();
    let json = serde_json::to_vec(&routes).unwrap();
    assert_eq!(parse_routes(&json), Err(TableError::TooManyEntries));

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

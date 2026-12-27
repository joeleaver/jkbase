use super::*;
use crate::tables::{parse_routes, parse_sites};

fn tables(routes: &str, sites: &str) -> Tables {
    Tables {
        routes: parse_routes(routes.as_bytes()).unwrap(),
        sites: parse_sites(sites.as_bytes()).unwrap(),
        ..Tables::default()
    }
}

fn req<'p>(caller: Caller, path: &'p str, host_site: Option<&'p str>) -> Request<'p, 'p> {
    Request {
        caller,
        method: Method::Get,
        path,
        upgrade: false,
        host_site,
    }
}

/// A decision, flattened for table comparison: `server:web`, `function:api`,
/// `legacy:hello`, `site:games:/space/`, `image:/x`, `upgrade`, `platform:Health`, `vm:Server`.
fn show(d: Decision<'_, '_>) -> String {
    match d {
        Decision::Platform(e) => format!("platform:{e:?}"),
        Decision::Server { name, .. } => format!("server:{name}"),
        Decision::Function { name, legacy } => {
            format!("{}:{name}", if legacy { "legacy" } else { "function" })
        }
        Decision::UpgradeRequired => "upgrade".into(),
        Decision::Static(t) => match t.root {
            StaticRoot::Site(s) => format!("site:{}:{}", s.name, t.rest),
            StaticRoot::Image => format!("image:{}", t.rest),
        },
        Decision::Vm(r) => format!("vm:{r:?}"),
    }
}

fn site_json(sites: &[(&str, &str)]) -> String {
    let sites: Vec<_> = sites
        .iter()
        .map(|(name, prefix)| {
            serde_json::json!({"name": name, "public": ".", "spa": false, "prefix": prefix})
        })
        .collect();
    serde_json::to_string(&sites).unwrap()
}

/// The depth rule: the deeper of the matching route and the matching site wins, a tie goes to
/// the route, and `/functions/{name}` counts as a route at `/functions`.
#[test]
fn the_deeper_prefix_wins_and_a_tie_goes_to_the_route() {
    let t = tables(
        r#"{"/": {"service":"server","name":"web"},
            "/api/*": {"service":"function","name":"api"},
            "/games/admin": {"service":"server","name":"admin"}}"#,
        &site_json(&[
            ("root", "/"),
            ("games", "/games"),
            ("old", "/old/"),
            ("apidocs", "/api/docs"),
            ("fndocs", "/functions/docs"),
            ("fn", "/functions"),
        ]),
    );
    for (path, want) in [
        // A deeper site beats a shallower route.
        ("/games/space/", "site:games:/space/"),
        ("/games", "site:games:"),
        ("/old/", "site:old:/"),
        ("/api/docs/x", "site:apidocs:/x"),
        // A tie — the `"/"` route vs the site at `/` — goes to the route.
        ("/", "server:web"),
        ("/index.html", "server:web"),
        // A deeper route beats a shallower site.
        ("/games/admin/users", "server:admin"),
        // Sites mount at segment boundaries, so these stay the routes'.
        ("/gamesx", "server:web"),
        ("/oldies/", "server:web"),
        ("/api/x", "function:api"),
        ("/api/docsx", "function:api"),
        // `/functions/{name}` is a route at `/functions` (depth 10): it ties with (so beats)
        // the site at `/functions`, and loses to a deeper site. (That site outranks the `/`
        // route, which would otherwise take the path first: routes come before it.)
        ("/functions/hello", "legacy:hello"),
        ("/functions/docs/", "site:fndocs:/"),
        ("/functions", "site:fn:"),
    ] {
        assert_eq!(show(t.decide(&req(Caller::Vm, path, None))), want, "{path}");
    }
}

/// Routes match by plain string prefix, most specific first; with no route and no site the
/// deployment root answers, with its SPA fallback.
#[test]
fn routes_without_sites_and_the_deployment_root() {
    let t = tables(
        r#"{"/api": {"service":"server","name":"bare"},
            "/api/projects/*": {"service":"server","name":"store"}}"#,
        "[]",
    );
    for (path, want) in [
        ("/api/projects/7", "server:store"),
        ("/api/me", "server:bare"),
        ("/apix", "server:bare"),
        ("/x/y", "image:/x/y"),
        ("/functions/f/a", "legacy:f"),
        ("/functions/", "legacy:"),
    ] {
        assert_eq!(show(t.decide(&req(Caller::Vm, path, None))), want, "{path}");
    }
    let d = t.decide(&req(Caller::Vm, "/x", None));
    let Decision::Static(target) = d else {
        panic!("{d:?}")
    };
    assert!(target.spa && target.block_internal());
}

/// A server that isn't running falls through to the next matching route, then the legacy
/// function route, then the site — exactly as if its route had not matched.
#[test]
fn a_declined_server_resumes_after_its_route() {
    let t = tables(
        r#"{"/api/*": {"service":"server","name":"api"},
            "/": {"service":"server","name":"web"}}"#,
        &site_json(&[("root", "/")]),
    );
    let r = req(Caller::Vm, "/api/x", None);
    let Decision::Server { name, resume } = t.decide(&r) else {
        panic!()
    };
    assert_eq!(name, "api");
    let Decision::Server { name, resume } = t.resume(&r, resume) else {
        panic!()
    };
    assert_eq!(name, "web");
    assert_eq!(show(t.resume(&r, resume)), "site:root:/api/x");

    let r = req(Caller::Vm, "/functions/f", None);
    let Decision::Server { resume, .. } = t.decide(&r) else {
        panic!()
    };
    assert_eq!(show(t.resume(&r, resume)), "legacy:f");
}

/// An upgrade to a function is refused (426) in the VM; an upgrade to a server or site passes.
#[test]
fn upgrades_to_functions_are_refused_in_the_vm() {
    let t = tables(
        r#"{"/fn": {"service":"function","name":"f"}, "/ws": {"service":"server","name":"s"}}"#,
        "[]",
    );
    for (path, want) in [
        ("/fn", "upgrade"),
        ("/functions/f", "upgrade"),
        ("/ws", "server:s"),
        ("/x", "image:/x"),
    ] {
        let r = Request {
            upgrade: true,
            ..req(Caller::Vm, path, None)
        };
        assert_eq!(show(t.decide(&r)), want, "{path}");
    }
}

/// The agent's control endpoints are exact paths; anything else under `/_jkbase/` is a tenant
/// path in the VM, and nothing under it is ever answered by the proxy.
#[test]
fn the_platform_namespace() {
    let t = tables(
        r#"{"/_jkbase/mail": {"service":"server","name":"mail"}}"#,
        &site_json(&[("root", "/")]),
    );
    for (path, want) in [
        ("/_jkbase/health", "platform:Health"),
        ("/_jkbase/db", "platform:Db"),
        ("/_jkbase/db/backup", "platform:DbBackup"),
        ("/_jkbase/db/restore", "platform:DbRestore"),
        ("/_jkbase/db/query", "platform:DbQuery"),
        ("/_jkbase/db/schema", "platform:DbSchema"),
        ("/_jkbase/db/status", "platform:DbStatus"),
        ("/_jkbase/db/rewrite-covers", "platform:DbRewriteCovers"),
        ("/_jkbase/sync", "platform:Sync"),
        ("/_jkbase/resync-clock", "platform:ResyncClock"),
        ("/_jkbase/logs", "platform:Logs"),
        ("/_jkbase/wrong-passwords", "platform:WrongPasswords"),
        ("/_jkbase/mail", "server:mail"),
        ("/_jkbase/health/", "site:root:/_jkbase/health/"),
        ("/_jkbase/Health", "site:root:/_jkbase/Health"),
        ("/_jkbase", "site:root:/_jkbase"),
    ] {
        assert_eq!(show(t.decide(&req(Caller::Vm, path, None))), want, "{path}");
    }
    for path in [
        "/_jkbase/health",
        "/_jkbase/mail",
        "/_jkbase/x",
        "/_jkbase/",
    ] {
        assert_eq!(
            show(t.decide(&req(Caller::Edge, path, None))),
            "vm:Platform",
            "{path}"
        );
    }
}

/// At the edge only static answers stay with the proxy: an upgrade, a method other than
/// GET/HEAD, and any route go to the VM — a server route even when it may not be running.
#[test]
fn the_edge_answers_only_static_files() {
    let t = tables(
        r#"{"/": {"service":"server","name":"web"}, "/fn": {"service":"function","name":"f"}}"#,
        &site_json(&[("games", "/games")]),
    );
    let edge = |path, method, upgrade| {
        show(t.decide(&Request {
            method,
            upgrade,
            ..req(Caller::Edge, path, None)
        }))
    };
    assert_eq!(edge("/games/x", Method::Get, false), "site:games:/x");
    assert_eq!(edge("/games/x", Method::Head, false), "site:games:/x");
    assert_eq!(edge("/games/x", Method::Other, false), "vm:Method");
    assert_eq!(edge("/games/x", Method::Get, true), "vm:Upgrade");
    assert_eq!(edge("/", Method::Get, false), "vm:Server");
    assert_eq!(edge("/fn/x", Method::Get, false), "vm:Function");
    // Routes come before `/functions/{name}`: the `/` server takes it here.
    assert_eq!(edge("/functions/f", Method::Get, false), "vm:Server");
    // The VM itself is never told to ask the VM.
    for path in ["/", "/fn", "/games/x", "/functions/f"] {
        for method in [Method::Get, Method::Other] {
            let d = t.decide(&Request {
                method,
                ..req(Caller::Vm, path, None)
            });
            assert!(!matches!(d, Decision::Vm(_)), "{path}: {d:?}");
        }
    }
}

/// Hostile request paths and site headers decide like any other path: nothing in the
/// decision resolves dot segments or escapes, so a traversal attempt is matched as the literal
/// string it is (and the static walk then refuses it).
#[test]
fn hostile_paths_and_headers() {
    let t = tables(
        r#"{"/api": {"service":"server","name":"api"}}"#,
        &site_json(&[("root", "/"), ("games", "/games")]),
    );
    for (path, host, want) in [
        ("/games/../api/x", None, "site:games:/../api/x"),
        ("/games/%2e%2e/api", None, "site:games:/%2e%2e/api"),
        ("/api/../games/x", None, "server:api"),
        ("/%2Fapi", None, "site:root:/%2Fapi"),
        ("//api", None, "site:root://api"),
        ("/functions/../x", None, "legacy:.."),
        ("/functions/%2e%2e", None, "legacy:%2e%2e"),
        // A header naming no site, or a traversal, is just an unknown site: plain prefix
        // routing.
        ("/x", Some("../victim"), "site:root:/x"),
        ("/games/x", Some(""), "site:games:/x"),
        ("/_site_games/x", None, "site:root:/_site_games/x"),
    ] {
        assert_eq!(show(t.decide(&req(Caller::Vm, path, host))), want, "{path}");
    }
}

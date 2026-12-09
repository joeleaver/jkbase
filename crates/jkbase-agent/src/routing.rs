//! Which tenant backend or static site serves a request path: the typed `[routes]` table and
//! the static sites, loaded from this VM's host-built metadata image, and the prefix rules
//! that choose between them.

use std::path::{Path, PathBuf};

/// A backend kind a tenant route can target. Resolved at the agent's deserialization
/// boundary ONLY (from `_routes.json` in this VM's host-built metadata image) — the proxy
/// stays unaware of function-vs-server (P0-INGRESS-HOST-TRUST). An unknown kind is dropped
/// (fail-closed) at load.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum RouteKind {
    Server,
    Function,
}

pub(crate) struct RouteEntry {
    pub(crate) prefix: String,
    /// Target backend name (server or function) within this project.
    pub(crate) name: String,
    pub(crate) kind: RouteKind,
}

pub(crate) struct SiteEntry {
    pub(crate) name: String,
    pub(crate) root: PathBuf,
    pub(crate) prefix: String,
    pub(crate) spa: bool,
    /// The host this site is bound to, as declared (`[sites.x] domain`), if any.
    pub(crate) domain: Option<String>,
}

pub(crate) fn load_sites_config(serve_dir: &Path) -> Vec<SiteEntry> {
    let sites_path = serve_dir.join("_sites.json");
    if !sites_path.exists() {
        return Vec::new();
    }

    let content = match std::fs::read_to_string(&sites_path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let sites: Vec<jkbase_common::config::ResolvedSite> = match serde_json::from_str(&content) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };

    // Order doesn't matter: `select_site` picks the longest matching prefix itself.
    sites
        .into_iter()
        .map(|s| {
            let root = serve_dir.join(format!("_site_{}", s.name));
            SiteEntry {
                name: s.name,
                root,
                prefix: s.prefix,
                spa: s.spa,
                domain: s.domain,
            }
        })
        .filter(|s| s.root.exists())
        .collect()
}

pub(crate) fn load_route_config(serve_dir: &Path) -> Vec<RouteEntry> {
    let routes_path = serve_dir.join("_routes.json");
    if !routes_path.exists() {
        return Vec::new();
    }

    let content = match std::fs::read_to_string(&routes_path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };

    let routes: std::collections::HashMap<String, jkbase_common::config::RouteTarget> =
        match serde_json::from_str(&content) {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

    let mut routes: Vec<RouteEntry> = routes
        .iter()
        .filter_map(|(prefix, target)| {
            // Typed backend kind; an unknown service is dropped (forward-compat + fail-closed)
            // rather than silently treated as a server.
            let kind = match target.service.as_str() {
                "server" => RouteKind::Server,
                "function" => RouteKind::Function,
                _ => return None,
            };
            Some(RouteEntry {
                prefix: prefix.clone(),
                name: target.name.clone(),
                kind,
            })
        })
        .collect();
    // The request loop takes the first match, so the most specific prefix must come first:
    // `/api/projects/*` wins over `/api/*` (the nginx `location` rule). `_routes.json` is
    // an unordered map, so without this, overlapping prefixes matched in whatever order
    // the map happened to iterate — differently across restarts. Ties break by name for a
    // stable order.
    routes.sort_by(|a, b| {
        let len = |r: &RouteEntry| r.prefix.trim_end_matches('*').len();
        len(b).cmp(&len(a)).then_with(|| a.prefix.cmp(&b.prefix))
    });
    routes
}

/// Where `prefix` mounts `path`, at a path-segment boundary: `Some(rest)` (the path below
/// the mount, `""` for the mount point itself) or `None`. `/play` mounts `/play` and
/// `/play/x` but not `/playground`; `/` (or `""`) mounts everything.
pub(crate) fn mount<'p>(prefix: &str, path: &'p str) -> Option<&'p str> {
    let p = prefix.trim_end_matches('/');
    let rest = path.strip_prefix(p)?;
    (p.is_empty() || rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

pub(crate) fn same_domain(a: &str, b: &str) -> bool {
    let norm = |d: &str| d.trim().trim_end_matches('.').to_ascii_lowercase();
    norm(a) == norm(b)
}

/// The static site that serves `path`, and the path within that site — the longest
/// matching prefix wins.
///
/// `host_site` is the site the proxy says this request's host is bound to (the trusted
/// `X-Jkbase-Site`). On a bound host the candidates are the sites bound to that same
/// domain plus the sites bound to none; the bound site with the shortest prefix is the
/// host's ROOT, serving its whole tree at `/` (whatever its own prefix), and every other
/// candidate is mounted at its prefix. So `studio` (`domain = "playweft"`) serves
/// `playweft.jkbase.app/` while `play` (`prefix = "/play"`, bound to the same domain or to
/// none) serves `/play/*` with its own SPA fallback. A site bound to a DIFFERENT domain is
/// never served on this host. The control plane records one site per host (the first to
/// claim it), so the domain — not that site's name — decides the candidates.
///
/// A host bound through the API to a site that declares no domain works the same way, with
/// that site as the root. Without a bound site, every site is a candidate at its prefix.
pub(crate) fn select_site<'s, 'p>(
    sites: &'s [SiteEntry],
    host_site: Option<&str>,
    path: &'p str,
) -> Option<SiteMatch<'s, 'p>> {
    let longest = |candidates: &mut dyn Iterator<Item = &'s SiteEntry>| {
        candidates
            .filter_map(|s| {
                mount(&s.prefix, path).map(|rest| SiteMatch {
                    site: s,
                    rest,
                    depth: prefix_depth(&s.prefix),
                })
            })
            .max_by_key(|m| m.depth)
    };
    let Some(bound) = host_site.and_then(|name| sites.iter().find(|s| s.name == name)) else {
        return longest(&mut sites.iter());
    };
    // Sites bound to this host's domain. A host bound through the API to a site that
    // declares no domain has just that one.
    let bound_here = |s: &SiteEntry| match (bound.domain.as_deref(), s.domain.as_deref()) {
        (Some(d), Some(e)) => same_domain(d, e),
        (None, _) => s.name == bound.name,
        (Some(_), None) => false,
    };
    let root = sites
        .iter()
        .filter(|s| bound_here(s))
        .min_by_key(|s| (s.prefix.trim_end_matches('/').len(), s.name != bound.name))
        .unwrap_or(bound);
    let mounted = longest(&mut sites.iter().filter(|s| {
        (s.domain.is_none() || bound_here(s))
            && s.name != root.name
            && !s.prefix.trim_end_matches('/').is_empty()
    }));
    // The root serves the host's whole tree, so it is mounted at `/` whatever its own prefix.
    Some(mounted.unwrap_or(SiteMatch {
        site: root,
        rest: path,
        depth: 0,
    }))
}

/// The static site chosen for a request: the site, the path within it, and how specific its
/// mount is ([`prefix_depth`] of the prefix it was matched at; 0 for a host's root site).
pub(crate) struct SiteMatch<'s, 'p> {
    pub(crate) site: &'s SiteEntry,
    pub(crate) rest: &'p str,
    pub(crate) depth: usize,
}

/// How specific a route or site prefix is: its length without the trailing `/` and route `*`,
/// so `/`, `` and `*` are 0 and `/games`, `/games/` and `/games*` are all 6. The request
/// handler serves whichever of the matching route and the matching site is deeper, and the
/// route on a tie — so a `"/"` route still beats a site at `/` (or a host's root site), while
/// a `/games` site is served beside it.
pub(crate) fn prefix_depth(prefix: &str) -> usize {
    prefix.trim_end_matches('*').trim_end_matches('/').len()
}

/// The implicit function route: `/functions/{name}` invokes function `name`.
pub(crate) const LEGACY_FUNCTIONS_PREFIX: &str = "/functions";

pub(crate) fn extract_function_name(path: &str) -> Option<String> {
    let parts: Vec<&str> = path.trim_start_matches('/').splitn(3, '/').collect();
    if parts.first() == Some(&"functions") {
        parts.get(1).map(|s| s.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_config_maps_kinds_and_drops_unknown() {
        let dir = std::env::temp_dir().join(format!("jkagent-routes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // server + function are typed; an unknown service is dropped (fail-closed), never
        // silently treated as a server.
        std::fs::write(
            dir.join("_routes.json"),
            r#"{
              "/api": {"service":"function","name":"api"},
              "/":    {"service":"server","name":"web"},
              "/x":   {"service":"bogus","name":"x"}
            }"#,
        )
        .unwrap();
        let routes = load_route_config(&dir);
        assert_eq!(routes.len(), 2, "the unknown-service route must be dropped");
        let api = routes.iter().find(|r| r.prefix == "/api").unwrap();
        assert_eq!(api.kind, RouteKind::Function);
        assert_eq!(api.name, "api");
        let web = routes.iter().find(|r| r.prefix == "/").unwrap();
        assert_eq!(web.kind, RouteKind::Server);
        assert!(!routes.iter().any(|r| r.prefix == "/x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Overlapping route prefixes resolve to the most specific one, whatever order the
    /// unordered `_routes.json` map parses in.
    #[test]
    fn routes_are_ordered_longest_prefix_first() {
        let dir = std::env::temp_dir().join(format!("jkagent-route-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("_routes.json"),
            r#"{
              "/*":             {"service":"server","name":"web"},
              "/api/*":         {"service":"server","name":"accounts"},
              "/api/projects/*":{"service":"server","name":"store"},
              "/api":           {"service":"server","name":"bare"},
              "/":              {"service":"server","name":"root"}
            }"#,
        )
        .unwrap();
        let order: Vec<String> = load_route_config(&dir)
            .into_iter()
            .map(|r| r.prefix)
            .collect();
        assert_eq!(order, ["/api/projects/*", "/api/*", "/api", "/", "/*"]);
        let first = |path: &str| {
            load_route_config(&dir)
                .into_iter()
                .find(|r| path.starts_with(r.prefix.trim_end_matches('*')))
                .map(|r| r.name)
        };
        assert_eq!(first("/api/projects/7").as_deref(), Some("store"));
        assert_eq!(first("/api/me").as_deref(), Some("accounts"));
        assert_eq!(first("/index.html").as_deref(), Some("root"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn site(name: &str, prefix: &str, domain: Option<&str>) -> SiteEntry {
        SiteEntry {
            name: name.into(),
            root: PathBuf::from(format!("/sites/{name}")),
            prefix: prefix.into(),
            spa: true,
            domain: domain.map(Into::into),
        }
    }

    /// `(site, path within it)` for a request, or `None`.
    fn pick(sites: &[SiteEntry], host_site: Option<&str>, path: &str) -> Option<(String, String)> {
        select_site(sites, host_site, path).map(|m| (m.site.name.clone(), m.rest.to_string()))
    }

    fn at(name: &str, rest: &str) -> Option<(String, String)> {
        Some((name.into(), rest.into()))
    }

    #[test]
    fn prefixes_mount_at_segment_boundaries() {
        assert_eq!(mount("/play", "/play"), Some(""));
        assert_eq!(mount("/play", "/play/"), Some("/"));
        assert_eq!(mount("/play/", "/play/abc/x.js"), Some("/abc/x.js"));
        assert_eq!(mount("/play", "/playground"), None);
        assert_eq!(mount("/f", "/favicon.ico"), None);
        assert_eq!(mount("/", "/anything"), Some("/anything"));
        assert_eq!(mount("", "/anything"), Some("/anything"));
    }

    /// Without a bound host, the longest matching prefix wins, at segment boundaries —
    /// antsome's layout on prod: `/faq` or `/apple` are not under the `/f` or `/app` SPAs
    /// (which used to answer them with their own index.html) but under the root site.
    #[test]
    fn unbound_hosts_pick_the_longest_prefix_at_a_segment_boundary() {
        let sites = [
            site("home", "/", None),
            site("f", "/f", None),
            site("app", "/app", None),
            site("terms", "/terms", None),
        ];
        assert_eq!(
            pick(&sites, None, "/favicon.ico"),
            at("home", "/favicon.ico")
        );
        assert_eq!(pick(&sites, None, "/f/abc"), at("f", "/abc"));
        assert_eq!(pick(&sites, None, "/f"), at("f", ""));
        assert_eq!(
            pick(&sites, None, "/apple-touch-icon.png"),
            at("home", "/apple-touch-icon.png")
        );
        assert_eq!(pick(&sites, None, "/app/settings"), at("app", "/settings"));
        // No root site: an unmatched path has no site.
        assert_eq!(pick(&sites[1..], None, "/other"), None);
    }

    /// The Playweft ask: the domain-bound root site serves the host, and a longer-prefix
    /// site — bound to the same domain or to none — serves its prefix with its own SPA.
    #[test]
    fn a_longer_prefix_site_is_served_on_a_bound_host() {
        for play_domain in [Some("playweft"), None, Some("PlayWeft.")] {
            let sites = [
                site("studio", "/", Some("playweft")),
                site("play", "/play", play_domain),
            ];
            // Whichever site the control plane recorded for the host: the first to claim
            // it, so `play` too when both declare the domain.
            let headers: &[&str] = if play_domain.is_some() {
                &["studio", "play"]
            } else {
                &["studio"]
            };
            for &header in headers {
                let h = Some(header);
                assert_eq!(
                    pick(&sites, h, "/"),
                    at("studio", "/"),
                    "{play_domain:?} {header}"
                );
                assert_eq!(pick(&sites, h, "/verify"), at("studio", "/verify"));
                assert_eq!(pick(&sites, h, "/play/p123"), at("play", "/p123"));
                assert_eq!(
                    pick(&sites, h, "/play/assets/g.wasm"),
                    at("play", "/assets/g.wasm")
                );
                assert_eq!(pick(&sites, h, "/playground"), at("studio", "/playground"));
            }
        }
    }

    /// A bound host never serves a site bound to a different domain, and an unbound root
    /// site doesn't displace the bound one.
    #[test]
    fn a_bound_host_only_serves_its_own_and_unbound_sites() {
        let sites = [
            site("www", "/", Some("example.com")),
            site("docs", "/docs", Some("docs.example.com")),
            site("blog", "/blog", None),
            site("fallback", "/", None),
        ];
        let h = Some("www");
        assert_eq!(pick(&sites, h, "/docs/intro"), at("www", "/docs/intro"));
        assert_eq!(pick(&sites, h, "/blog/post"), at("blog", "/post"));
        assert_eq!(pick(&sites, h, "/"), at("www", "/"));
        // On docs' own host, docs is the root (its `/docs` prefix doesn't apply there).
        assert_eq!(pick(&sites, Some("docs"), "/intro"), at("docs", "/intro"));
        assert_eq!(pick(&sites, Some("docs"), "/blog/x"), at("blog", "/x"));
        // The project's own host (no binding): plain prefix routing over every site.
        assert_eq!(pick(&sites, None, "/docs/intro"), at("docs", "/intro"));
        assert_eq!(pick(&sites, None, "/x"), at("fallback", "/x"));
    }

    /// A single domain-bound site is served whole on its host, as before — including
    /// when it declares a prefix of its own.
    #[test]
    fn a_lone_bound_site_still_serves_its_whole_tree() {
        let sites = [site("docs", "/docs", Some("docs")), site("home", "/", None)];
        assert_eq!(pick(&sites, Some("docs"), "/"), at("docs", "/"));
        assert_eq!(pick(&sites, Some("docs"), "/docs/x"), at("docs", "/docs/x"));
        // An API-bound host whose site declares no domain: that site is the root, and
        // unbound longer prefixes still mount.
        let sites = [site("main", "/", None), site("admin", "/admin", None)];
        assert_eq!(
            pick(&sites, Some("main"), "/admin/users"),
            at("admin", "/users")
        );
        assert_eq!(pick(&sites, Some("main"), "/x"), at("main", "/x"));
        // A header naming no deployed site falls back to plain prefix routing.
        assert_eq!(pick(&sites, Some("gone"), "/x"), at("main", "/x"));
    }

    #[test]
    fn prefix_depth_ignores_trailing_slash_and_star() {
        for (prefix, depth) in [
            ("", 0),
            ("/", 0),
            ("*", 0),
            ("/*", 0),
            ("/games", 6),
            ("/games/", 6),
            ("/games*", 6),
            ("/games/*", 6),
        ] {
            assert_eq!(prefix_depth(prefix), depth, "{prefix:?}");
        }
    }

    #[test]
    fn a_site_match_reports_its_mount_depth() {
        let depth = |sites: &[SiteEntry], host: Option<&str>, path: &str| {
            select_site(sites, host, path).map(|m| m.depth)
        };
        let sites = vec![
            site("root", "/", None),
            site("games", "/games/", None),
            site("main", "/main", Some("example.com")),
        ];
        assert_eq!(depth(&sites, None, "/games/x"), Some(6));
        assert_eq!(depth(&sites, None, "/x"), Some(0));
        // A host's root site serves the whole tree, so it counts as mounted at `/` even
        // though its own prefix is longer.
        assert_eq!(depth(&sites, Some("main"), "/x"), Some(0));
        assert_eq!(depth(&sites, Some("main"), "/games/x"), Some(6));
    }

    #[test]
    fn function_name_extraction() {
        assert_eq!(
            extract_function_name("/functions/hello"),
            Some("hello".into())
        );
        assert_eq!(
            extract_function_name("/functions/hello/world"),
            Some("hello".into())
        );
        assert_eq!(extract_function_name("/api/foo"), None);
        assert_eq!(extract_function_name("/"), None);
    }
}

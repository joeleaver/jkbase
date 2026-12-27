use super::*;

fn site(name: &str, prefix: &str, domain: Option<&str>) -> SiteEntry {
    SiteEntry {
        name: name.into(),
        prefix: prefix.into(),
        spa: true,
        domain: domain.map(Into::into),
        headers: Default::default(),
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
    assert_eq!(function_name("/functions/hello"), Some("hello"));
    assert_eq!(function_name("/functions/hello/world"), Some("hello"));
    assert_eq!(function_name("/functions/"), Some(""));
    assert_eq!(function_name("/functions"), None);
    assert_eq!(function_name("/functionsx/a"), None);
    assert_eq!(function_name("/api/foo"), None);
    assert_eq!(function_name("/"), None);
}

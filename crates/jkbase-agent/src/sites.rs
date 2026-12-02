//! Static-site selection (`_sites.json`): which site serves a request path on a given host.

use std::path::{Path, PathBuf};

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
) -> Option<(&'s SiteEntry, &'p str)> {
    let longest = |candidates: &mut dyn Iterator<Item = &'s SiteEntry>| {
        candidates
            .filter_map(|s| mount(&s.prefix, path).map(|rest| (s, rest)))
            .max_by_key(|(s, _)| s.prefix.trim_end_matches('/').len())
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
    Some(mounted.unwrap_or((root, path)))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        select_site(sites, host_site, path).map(|(s, rest)| (s.name.clone(), rest.to_string()))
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
}

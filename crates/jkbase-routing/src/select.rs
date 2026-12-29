//! The prefix rules: where a route or site prefix mounts a path, how deep it is, and which
//! static site serves a request path.

use crate::tables::SiteEntry;

/// Where `prefix` mounts `path`, at a path-segment boundary: `Some(rest)` (the path below
/// the mount, `""` for the mount point itself) or `None`. `/play` mounts `/play` and
/// `/play/x` but not `/playground`; `/` (or `""`) mounts everything.
pub fn mount<'p>(prefix: &str, path: &'p str) -> Option<&'p str> {
    let p = prefix.trim_end_matches('/');
    let rest = path.strip_prefix(p)?;
    (p.is_empty() || rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

pub fn same_domain(a: &str, b: &str) -> bool {
    fn bare(d: &str) -> &str {
        d.trim().trim_end_matches('.')
    }
    bare(a).eq_ignore_ascii_case(bare(b))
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
pub fn select_site<'s, 'p>(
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
#[derive(Clone, Copy, Debug)]
pub struct SiteMatch<'s, 'p> {
    pub site: &'s SiteEntry,
    pub rest: &'p str,
    pub depth: usize,
}

/// How specific a route or site prefix is: its length without the trailing `/` and route `*`,
/// so `/`, `` and `*` are 0 and `/games`, `/games/` and `/games*` are all 6. The decision
/// takes whichever of the matching route and the matching site is deeper, and the route on a
/// tie — so a `"/"` route still beats a site at `/` (or a host's root site), while a `/games`
/// site is served beside it.
pub fn prefix_depth(prefix: &str) -> usize {
    prefix.trim_end_matches('*').trim_end_matches('/').len()
}

/// The implicit function route: `/functions/{name}` invokes function `name`.
pub const LEGACY_FUNCTIONS_PREFIX: &str = "/functions";

/// The function a `/functions/{name}[/…]` path names (`""` for `/functions/`, which names
/// no function), or `None` for any other path.
pub fn function_name(path: &str) -> Option<&str> {
    let mut parts = path.trim_start_matches('/').splitn(3, '/');
    if parts.next() == Some("functions") {
        parts.next()
    } else {
        None
    }
}

#[cfg(test)]
#[path = "select_tests.rs"]
mod tests;

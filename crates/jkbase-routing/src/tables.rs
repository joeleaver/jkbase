//! The routing tables a deploy writes into its tree — `_routes.json` (the typed `[routes]`
//! table) and `_sites.json` (the static sites) — parsed as TENANT input.
//!
//! The server writes both from a validated `jkbase.toml`, but a raw `POST /deploy` upload can
//! supply its own, and the host proxy will open site directories by these names. So a whole
//! table is refused ([`TableError`]) when it is too large, has too many entries, or names a
//! site that is not one plain path component: a site named `../../victim/…` would otherwise
//! point the site's directory at another tenant. A refused table is "no table", exactly as an
//! unparseable one always was; the proxy treats it as doubt and leaves the request to the VM.

use std::collections::HashMap;

/// Largest `_routes.json` / `_sites.json` accepted. A real one is a few hundred bytes per entry.
pub const MAX_TABLE_BYTES: usize = 1 << 20;
/// Most sites in `_sites.json`. A manifest declares a handful.
pub const MAX_SITES: usize = 256;
/// Most routes in `_routes.json`.
pub const MAX_ROUTES: usize = 1024;
/// Longest site name: the server's own intake limit (`validate_manifest`'s `name_ok`).
pub const MAX_SITE_NAME: usize = 64;

/// A backend kind a tenant route can target. Resolved here, at the deserialization boundary
/// ONLY — the proxy stays unaware of function-vs-server (P0-INGRESS-HOST-TRUST). An unknown
/// kind is dropped (fail-closed) at parse.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RouteKind {
    Server,
    Function,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteEntry {
    pub prefix: String,
    /// Target backend name (server or function) within this project.
    pub name: String,
    pub kind: RouteKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteEntry {
    /// One plain path component ([`site_name_ok`]); the site's files live in [`Self::dir_name`].
    pub name: String,
    pub prefix: String,
    pub spa: bool,
    /// The host this site is bound to, as declared (`[sites.x] domain`), if any.
    pub domain: Option<String>,
}

impl SiteEntry {
    /// The site's directory under the deployment root: `_site_<name>`.
    pub fn dir_name(&self) -> String {
        format!("_site_{}", self.name)
    }
}

/// Why a whole table was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum TableError {
    /// Over [`MAX_TABLE_BYTES`].
    TooLarge,
    /// Not the table's JSON shape.
    Malformed,
    /// Over [`MAX_SITES`] / [`MAX_ROUTES`].
    TooManyEntries,
    /// A site name that is not one plain path component.
    BadSiteName(String),
}

impl std::fmt::Display for TableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(f, "larger than {MAX_TABLE_BYTES} bytes"),
            Self::Malformed => write!(f, "not valid table JSON"),
            Self::TooManyEntries => write!(f, "too many entries"),
            Self::BadSiteName(n) => write!(f, "invalid site name {n:?}"),
        }
    }
}

impl std::error::Error for TableError {}

/// Whether `name` may name a site: 1–[`MAX_SITE_NAME`] characters of `[A-Za-z0-9_-]`, the
/// exact rule the server applies to every manifest name at intake, so every deploy it builds
/// passes. That rules out `/`, `.` (so `..`), NUL and every other byte that could make
/// `_site_<name>` anything but one plain component under the deployment root.
///
/// A leading `_` is allowed: the intake rule allows it, and the name is only ever used inside
/// `_site_<name>`, never as a component of its own, so it cannot reach a platform file.
pub fn site_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SITE_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Parse `_sites.json`. Order doesn't matter: [`crate::select_site`] picks the longest
/// matching prefix itself.
pub fn parse_sites(bytes: &[u8]) -> Result<Vec<SiteEntry>, TableError> {
    if bytes.len() > MAX_TABLE_BYTES {
        return Err(TableError::TooLarge);
    }
    let sites: Vec<jkbase_common::config::ResolvedSite> =
        serde_json::from_slice(bytes).map_err(|_| TableError::Malformed)?;
    if sites.len() > MAX_SITES {
        return Err(TableError::TooManyEntries);
    }
    sites
        .into_iter()
        .map(|s| {
            if !site_name_ok(&s.name) {
                return Err(TableError::BadSiteName(s.name));
            }
            Ok(SiteEntry {
                name: s.name,
                prefix: s.prefix,
                spa: s.spa,
                domain: s.domain,
            })
        })
        .collect()
}

/// Parse `_routes.json`, most specific prefix first.
pub fn parse_routes(bytes: &[u8]) -> Result<Vec<RouteEntry>, TableError> {
    if bytes.len() > MAX_TABLE_BYTES {
        return Err(TableError::TooLarge);
    }
    let routes: HashMap<String, jkbase_common::config::RouteTarget> =
        serde_json::from_slice(bytes).map_err(|_| TableError::Malformed)?;
    if routes.len() > MAX_ROUTES {
        return Err(TableError::TooManyEntries);
    }
    let mut routes: Vec<RouteEntry> = routes
        .into_iter()
        .filter_map(|(prefix, target)| {
            // Typed backend kind; an unknown service is dropped (forward-compat + fail-closed)
            // rather than silently treated as a server.
            let kind = match target.service.as_str() {
                "server" => RouteKind::Server,
                "function" => RouteKind::Function,
                _ => return None,
            };
            Some(RouteEntry {
                prefix,
                name: target.name,
                kind,
            })
        })
        .collect();
    // The decision takes the first match, so the most specific prefix must come first:
    // `/api/projects/*` wins over `/api/*` (the nginx `location` rule). `_routes.json` is
    // an unordered map, so without this, overlapping prefixes matched in whatever order
    // the map happened to iterate — differently across restarts. Ties break by prefix for a
    // stable order.
    routes.sort_by(|a, b| {
        let len = |r: &RouteEntry| r.prefix.trim_end_matches('*').len();
        len(b).cmp(&len(a)).then_with(|| a.prefix.cmp(&b.prefix))
    });
    Ok(routes)
}

/// A deployment's routing tables: routes most specific first, and its static sites.
#[derive(Clone, Debug, Default)]
pub struct Tables {
    pub routes: Vec<RouteEntry>,
    pub sites: Vec<SiteEntry>,
}

#[cfg(test)]
#[path = "tables_tests.rs"]
mod tests;

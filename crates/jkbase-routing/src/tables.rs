//! The routing tables a deploy writes into its tree — `_routes.json` (the typed `[routes]`
//! table) and `_sites.json` (the static sites) — parsed as TENANT input.
//!
//! The server writes both from a validated `jkbase.toml`, but a raw `POST /deploy` upload can
//! supply its own, and the host proxy will open site directories by these names. So the strict
//! parsers ([`parse_sites`], [`parse_routes`], [`Tables::parse`]) refuse a whole table
//! ([`TableError`]) when it is too large, has too many entries, or names a site that is not one
//! plain path component: a site named `../../victim/…` would otherwise point the site's
//! directory at another tenant. Deploy intake runs the same parsers, so a tree they refuse
//! never goes live; a refused table is never "no table" — [`Tables::parse`] returns the
//! refusal, and an edge caller leaves every request of that deployment to the VM.
//!
//! The in-VM agent instead parses with [`parse_sites_in_vm`] / [`parse_routes_in_vm`]: exactly
//! as lenient as it was before these limits existed, so a deployment that went live before
//! intake enforced them keeps serving after the agent upgrades.

use crate::headers::HeaderRules;
use jkbase_common::config::ResolvedSite;
use std::collections::HashMap;

/// Largest `_routes.json` / `_sites.json` accepted. A real one is a few hundred bytes per entry.
pub const MAX_TABLE_BYTES: usize = 1 << 20;
/// Most sites in `_sites.json`. A manifest declares a handful.
pub const MAX_SITES: usize = 256;
/// Most headers and paths with headers in `_sites.json`, over all sites. The edge keeps
/// the parsed table, so this and [`MAX_TABLE_HEADER_BYTES`] bound what headers add to that.
pub const MAX_TABLE_HEADERS: usize = 1024;
/// Most bytes of header names, values and paths, over all sites.
pub const MAX_TABLE_HEADER_BYTES: usize = 64 * 1024;
/// Most routes in `_routes.json`.
pub const MAX_ROUTES: usize = 1024;
/// Longest site name: the server's own intake limit (`validate_manifest`'s `name_ok`).
pub const MAX_SITE_NAME: usize = 64;
/// Longest route or site prefix. With the entry limits it bounds what a decision costs, which
/// the edge pays on its own threads for each request.
pub const MAX_PREFIX: usize = 256;
/// Longest site domain: the longest DNS name, with its final dot.
pub const MAX_DOMAIN: usize = 254;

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
    /// The site's own response headers.
    pub headers: HeaderRules,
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
    /// Over [`MAX_SITES`] / [`MAX_ROUTES`]: `found` entries, `max` allowed.
    TooManyEntries { found: usize, max: usize },
    /// A site name that is not one plain path component.
    BadSiteName(String),
    /// A `what` of `len` bytes, more than the `max` allowed.
    TooLong {
        what: &'static str,
        len: usize,
        max: usize,
    },
    /// Over [`MAX_TABLE_HEADERS`] or [`MAX_TABLE_HEADER_BYTES`].
    TooManyHeaders { entries: usize, bytes: usize },
    /// A site's `headers` break a rule of [`crate::headers`].
    BadHeaders { site: String, why: String },
}

impl std::fmt::Display for TableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(f, "larger than {MAX_TABLE_BYTES} bytes"),
            Self::Malformed => write!(f, "not valid table JSON"),
            Self::TooManyEntries { found, max } => {
                write!(f, "{found} entries, more than the {max} allowed")
            }
            Self::BadSiteName(n) => write!(
                f,
                "invalid site name {n:?}: must be 1-{MAX_SITE_NAME} chars of [A-Za-z0-9_-]"
            ),
            Self::TooLong { what, len, max } => {
                write!(f, "a {what} of {len} bytes, more than the {max} allowed")
            }
            Self::TooManyHeaders { entries, bytes } => write!(
                f,
                "{entries} headers and paths of {bytes} bytes over all sites, more than the \
                 {MAX_TABLE_HEADERS} and {MAX_TABLE_HEADER_BYTES} bytes allowed"
            ),
            Self::BadHeaders { site, why } => write!(f, "site {site:?} headers: {why}"),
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

/// Parse `_sites.json` strictly: the intake and host-edge rules. Order doesn't matter:
/// [`crate::select_site`] picks the longest matching prefix itself.
pub fn parse_sites(bytes: &[u8]) -> Result<Vec<SiteEntry>, TableError> {
    if bytes.len() > MAX_TABLE_BYTES {
        return Err(TableError::TooLarge);
    }
    let sites: Vec<ResolvedSite> =
        serde_json::from_slice(bytes).map_err(|_| TableError::Malformed)?;
    if sites.len() > MAX_SITES {
        return Err(TableError::TooManyEntries {
            found: sites.len(),
            max: MAX_SITES,
        });
    }
    if let Some(bad) = sites.iter().find(|s| !site_name_ok(&s.name)) {
        return Err(TableError::BadSiteName(bad.name.clone()));
    }
    for s in &sites {
        within("site prefix", &s.prefix, MAX_PREFIX)?;
        within("site domain", s.domain.as_deref().unwrap_or(""), MAX_DOMAIN)?;
    }
    // Before any site's rules are made.
    let (entries, bytes) = (sites.iter().map(|s| s.headers.size()))
        .fold((0, 0), |(e, b), (entries, bytes)| (e + entries, b + bytes));
    if entries > MAX_TABLE_HEADERS || bytes > MAX_TABLE_HEADER_BYTES {
        return Err(TableError::TooManyHeaders { entries, bytes });
    }
    sites
        .into_iter()
        .map(|s| match HeaderRules::new(&s.headers) {
            Ok(headers) => Ok(site_entry(s, headers)),
            Err(why) => Err(TableError::BadHeaders { site: s.name, why }),
        })
        .collect()
}

fn within(what: &'static str, value: &str, max: usize) -> Result<(), TableError> {
    let len = value.len();
    if len > max {
        return Err(TableError::TooLong { what, len, max });
    }
    Ok(())
}

/// Parse `_sites.json` as the in-VM agent always has: no size or count limit, and any site
/// name. Only malformed JSON is refused.
///
/// Inside the VM the tables, the site directories and the agent reading them all belong to the
/// one tenant whose deployment this is (a raw upload writes all of them), so a name that is not
/// one plain component can only reach that tenant's own guest filesystem — never the host's or
/// another tenant's. The strict rules exist for the HOST, which never uses this parser.
///
/// `headers` that break the rules are the one thing not taken as written: that site is served
/// without them, never dropped for them (a table from before they had a meaning may say anything).
/// Ones that don't even parse (the wrong shape, a repeated key, too many) cost every site its own.
pub fn parse_sites_in_vm(bytes: &[u8]) -> Result<Vec<SiteEntry>, TableError> {
    let sites: Vec<ResolvedSite> = serde_json::from_slice(bytes)
        .or_else(|_| {
            let sites: Vec<SiteWithoutHeaders> = serde_json::from_slice(bytes)?;
            Ok(sites.into_iter().map(ResolvedSite::from).collect())
        })
        .map_err(|_: serde_json::Error| TableError::Malformed)?;
    Ok(sites
        .into_iter()
        .map(|s| {
            let headers = HeaderRules::new(&s.headers).unwrap_or_default();
            site_entry(s, headers)
        })
        .collect())
}

/// A site read past `headers` that aren't even the right shape. As strict as [`ResolvedSite`]
/// about the rest.
#[derive(serde::Deserialize)]
struct SiteWithoutHeaders {
    name: String,
    public: String,
    spa: bool,
    prefix: String,
    #[serde(default)]
    domain: Option<String>,
}

impl From<SiteWithoutHeaders> for ResolvedSite {
    fn from(s: SiteWithoutHeaders) -> Self {
        Self {
            name: s.name,
            public: s.public,
            spa: s.spa,
            prefix: s.prefix,
            domain: s.domain,
            headers: Default::default(),
            built: false,
            unnamed: false,
        }
    }
}

fn site_entry(s: ResolvedSite, headers: HeaderRules) -> SiteEntry {
    SiteEntry {
        name: s.name,
        prefix: s.prefix,
        spa: s.spa,
        domain: s.domain,
        headers,
    }
}

/// Parse `_routes.json` strictly (the intake and host-edge rules), most specific prefix first.
pub fn parse_routes(bytes: &[u8]) -> Result<Vec<RouteEntry>, TableError> {
    if bytes.len() > MAX_TABLE_BYTES {
        return Err(TableError::TooLarge);
    }
    let routes = routes_json(bytes)?;
    // Counted as written, before unknown kinds are dropped.
    if routes.len() > MAX_ROUTES {
        return Err(TableError::TooManyEntries {
            found: routes.len(),
            max: MAX_ROUTES,
        });
    }
    for prefix in routes.keys() {
        within("route prefix", prefix, MAX_PREFIX)?;
    }
    Ok(typed_routes(routes))
}

/// Parse `_routes.json` as the in-VM agent always has: no size or count limit (see
/// [`parse_sites_in_vm`]). Only malformed JSON is refused.
pub fn parse_routes_in_vm(bytes: &[u8]) -> Result<Vec<RouteEntry>, TableError> {
    routes_json(bytes).map(typed_routes)
}

fn routes_json(
    bytes: &[u8],
) -> Result<HashMap<String, jkbase_common::config::RouteTarget>, TableError> {
    serde_json::from_slice(bytes).map_err(|_| TableError::Malformed)
}

fn typed_routes(routes: HashMap<String, jkbase_common::config::RouteTarget>) -> Vec<RouteEntry> {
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
    routes
}

/// A deployment's routing tables: routes most specific first, and its static sites.
#[derive(Clone, Debug, Default)]
pub struct Tables {
    pub routes: Vec<RouteEntry>,
    pub sites: Vec<SiteEntry>,
    /// Headers for the deployment root's own files. See [`Self::retain_sites`].
    pub root_headers: HeaderRules,
}

/// The site whose files are the deployment root when it is the only one: what `[hosting]`
/// becomes, and a lone `[sites.default]`.
const ROOT_SITE: &str = "default";

impl Tables {
    /// Drop every site whose folder the deployment doesn't have. When that is the default site,
    /// its files are the deployment root, so the root answers with its headers.
    pub fn retain_sites<E>(
        &mut self,
        mut has_folder: impl FnMut(&SiteEntry) -> Result<bool, E>,
    ) -> Result<(), E> {
        for site in std::mem::take(&mut self.sites) {
            if has_folder(&site)? {
                self.sites.push(site);
            } else if site.name == ROOT_SITE {
                self.root_headers = site.headers;
            }
        }
        Ok(())
    }

    /// Both tables, strictly — `None` for a table the deployment does not have.
    ///
    /// `Err` is a REFUSED deployment, not an empty one: deploy intake refuses it outright, and
    /// a host-edge caller must leave every request of that deployment to the VM (whose agent
    /// still routes it, see [`parse_sites_in_vm`]). Treating it as empty would 404 every site.
    pub fn parse(routes: Option<&[u8]>, sites: Option<&[u8]>) -> Result<Self, TableError> {
        Ok(Self {
            routes: routes.map(parse_routes).transpose()?.unwrap_or_default(),
            sites: sites.map(parse_sites).transpose()?.unwrap_or_default(),
            root_headers: HeaderRules::default(),
        })
    }
}

#[cfg(test)]
#[path = "tables_tests.rs"]
mod tests;

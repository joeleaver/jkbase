//! A static site's own response headers (`[sites.<name>.headers]`, `[hosting.headers]`): what a
//! tenant may set, and which value a path gets. Both servers ask [`StaticTarget::headers`], so
//! they cannot disagree.
//!
//! TENANT input ([`HeadersConfig`] in `_sites.json`, which a raw upload can write): only
//! [`HeaderRules::new`] makes rules, so whatever is served has passed every check here — at
//! deploy intake and again at each server's own parse. Bounded in number and size, names are
//! tokens, values visible ASCII (no CR/LF), and nothing the platform decides itself.
//!
//! [`StaticTarget::headers`]: crate::StaticTarget::headers

use crate::request_path::percent_decode;
use jkbase_common::config::{HeaderSetting, HeadersConfig};

/// Most header lines one site may declare, over all its paths. Below hyper's 100 headers per
/// message with room for the platform's own.
pub const MAX_HEADERS: usize = 64;
/// Most paths with headers of their own.
pub const MAX_HEADER_PATHS: usize = 32;
/// Most bytes of names, values and paths together, per site.
pub const MAX_HEADER_BYTES: usize = 8 * 1024;

/// Headers a site can't set, lowercase, and why.
const RESERVED: &[(&[&str], &str)] = &[
    (
        &[
            "content-length",
            "content-encoding",
            "content-type",
            "content-range",
            "accept-ranges",
            "location",
            "date",
        ],
        "jkbase sets it from the file it serves",
    ),
    (
        &[
            "cache-control",
            "expires",
            "pragma",
            "age",
            "vary",
            "etag",
            "last-modified",
            "cache-status",
            "cache-tag",
        ],
        "jkbase decides how files are cached",
    ),
    (
        &["set-cookie", "set-cookie2"],
        "a static site can't set cookies",
    ),
    (
        &[
            "connection",
            "keep-alive",
            "te",
            "trailer",
            "transfer-encoding",
            "upgrade",
        ],
        "it belongs to the connection, not the page",
    ),
    (
        &["strict-transport-security", "alt-svc"],
        "jkbase decides how browsers connect",
    ),
    (
        &["clear-site-data"],
        "it can clear cookies of other sites under the same domain",
    ),
];

/// The same, by prefix.
const RESERVED_PREFIXES: &[(&str, &str)] = &[
    ("x-jkbase-", "it is internal to jkbase"),
    ("proxy-", "it belongs to the connection, not the page"),
    ("cdn-", "jkbase decides how files are cached"),
    ("surrogate-", "jkbase decides how files are cached"),
];

/// One site's checked rules, least specific first. Empty (the default) adds nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderRules(Vec<Rule>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    scope: Scope,
    /// Lowercase name, value.
    headers: Vec<(String, String)>,
}

/// Ordered by how specific it is: the whole site, then paths by depth, an exact path after the
/// folder of the same depth.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    Site,
    Path {
        depth: usize,
        exact: bool,
        segments: Vec<String>,
    },
}

impl Scope {
    /// `/a/b` is exactly that path; `/a/b/*` is `/a/b` and everything below it.
    fn parse(path: &str) -> Result<Self, String> {
        let refuse = |why: &str| Err(format!("path {:?} {why}", shown(path)));
        if path.contains(|c: char| c.is_control() || matches!(c, '%' | '?' | '#' | '\\')) {
            return refuse("must be written as the file is named, without escapes or a query");
        }
        let (folder, exact) = match path.strip_suffix("/*") {
            Some(folder) => (folder, false),
            None => (path.strip_suffix('/').unwrap_or(path), true),
        };
        if folder.contains('*') {
            return refuse("may only have a `*` as its last part, as in \"/folder/*\"");
        }
        let segments: Vec<String> = match folder.strip_prefix('/') {
            Some(rest) => rest.split('/').map(str::to_string).collect(),
            // `/` and `/*`.
            None => Vec::new(),
        };
        if segments.iter().any(|s| matches!(&**s, "" | "." | "..")) {
            return refuse("has an empty, `.` or `..` part");
        }
        Ok(Self::Path {
            depth: segments.len(),
            exact,
            segments,
        })
    }

    fn covers(&self, path: &[Vec<u8>]) -> bool {
        match self {
            Self::Site => true,
            Self::Path {
                depth,
                exact,
                segments,
            } => {
                (path.len() == *depth || (!exact && path.len() > *depth))
                    && segments.iter().zip(path).all(|(s, p)| s.as_bytes() == p)
            }
        }
    }
}

impl HeaderRules {
    /// Check `config` and order its rules. `Err` says what is wrong, naming the header or path.
    pub fn new(config: &HeadersConfig) -> Result<Self, String> {
        let mut site = Vec::new();
        let mut rules = Vec::new();
        let (mut count, mut bytes) = (0, 0);
        for (key, setting) in &config.0 {
            match setting {
                HeaderSetting::Value(value) => {
                    if key.starts_with('/') {
                        return Err(format!(
                            "path {:?} needs a table of headers, not a value",
                            shown(key)
                        ));
                    }
                    count += 1;
                    bytes += key.len() + value.len();
                    site.push(header(key, value)?);
                }
                HeaderSetting::Path(headers) => {
                    if !key.starts_with('/') {
                        return Err(format!(
                            "{:?} is a table, so it must be a path starting with \"/\"",
                            shown(key)
                        ));
                    }
                    let mut set = Vec::with_capacity(headers.len().min(MAX_HEADERS));
                    bytes += key.len();
                    for (name, value) in headers {
                        count += 1;
                        bytes += name.len() + value.len();
                        set.push(header(name, value)?);
                    }
                    rules.push(Rule {
                        scope: Scope::parse(key)?,
                        headers: set,
                    });
                }
            }
        }
        if count > MAX_HEADERS {
            return Err(format!(
                "{count} headers, more than the {MAX_HEADERS} allowed"
            ));
        }
        if rules.len() > MAX_HEADER_PATHS {
            return Err(format!(
                "{} paths, more than the {MAX_HEADER_PATHS} allowed",
                rules.len()
            ));
        }
        if bytes > MAX_HEADER_BYTES {
            return Err(format!(
                "{bytes} bytes in all, more than the {MAX_HEADER_BYTES} allowed"
            ));
        }
        if !site.is_empty() {
            rules.push(Rule {
                scope: Scope::Site,
                headers: site,
            });
        }
        rules.sort_by(|a, b| a.scope.cmp(&b.scope));
        if rules.windows(2).any(|w| w[0].scope == w[1].scope) {
            return Err(
                "the same path is given twice (a trailing \"/\" makes no difference)".into(),
            );
        }
        for rule in &mut rules {
            // Names are case-insensitive, so `X-A` and `x-a` in one table are the same header.
            rule.headers.sort();
            if let Some(w) = rule.headers.windows(2).find(|w| w[0].0 == w[1].0) {
                return Err(format!("header {:?} is given twice", w[0].0));
            }
        }
        Ok(Self(rules))
    }

    /// The headers for `rest`, the request path below the site's mount, still percent-encoded.
    /// Every rule covering it applies; for a header several of them set, the most specific wins.
    pub(crate) fn for_path(&self, rest: &str) -> Vec<(&str, &str)> {
        if self.0.is_empty() {
            return Vec::new();
        }
        // Segments as `SitePath` reads them, so no other spelling of a path (`//a`, `/%61`)
        // escapes its rule. A malformed one still gets an SPA site's page: compared as written.
        let path: Vec<Vec<u8>> = rest
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| percent_decode(s).unwrap_or_else(|_| s.as_bytes().to_vec()))
            .collect();
        let mut out: Vec<(&str, &str)> = Vec::new();
        for rule in self.0.iter().filter(|r| r.scope.covers(&path)) {
            for (name, value) in &rule.headers {
                match out.iter_mut().find(|(n, _)| n == name) {
                    Some(set) => set.1 = value,
                    None => out.push((name, value)),
                }
            }
        }
        out
    }
}

/// One header, checked: its name lowercased, and its value.
fn header(name: &str, value: &str) -> Result<(String, String), String> {
    let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    if name.is_empty() || name.len() > 128 || !name.bytes().all(token) {
        return Err(format!("{:?} is not a header name", shown(name)));
    }
    let lower = name.to_ascii_lowercase();
    let reserved = RESERVED
        .iter()
        .find(|(names, _)| names.contains(&&*lower))
        .map(|(_, why)| why)
        .or_else(|| {
            RESERVED_PREFIXES
                .iter()
                .find(|(prefix, _)| lower.starts_with(prefix))
                .map(|(_, why)| why)
        });
    if let Some(why) = reserved {
        return Err(format!("header {name:?} can't be set: {why}"));
    }
    // Outer spaces are dropped on the wire, so the VM's answer would differ from the edge's.
    if value.is_empty()
        || value.trim() != value
        || !value.bytes().all(|b| (0x20..0x7f).contains(&b))
    {
        return Err(format!(
            "header {name:?} needs a value of plain ASCII characters on one line, with no space around it"
        ));
    }
    Ok((lower, value.to_string()))
}

/// The start of tenant text, for a message.
fn shown(s: &str) -> String {
    s.chars().take(80).collect()
}

#[cfg(test)]
#[path = "headers_tests.rs"]
mod tests;

//! Who answers a request: the platform's own endpoints, a server or function route, or a
//! static site (or the deployment root's static files).

use crate::headers::HeaderRules;
use crate::select::{LEGACY_FUNCTIONS_PREFIX, function_name, prefix_depth, select_site};
use crate::tables::{RouteKind, SiteEntry, Tables};
use crate::walk::{StaticWalk, Step};

/// The platform's own namespace. In the VM its control endpoints answer here; the proxy
/// never answers anything under it.
pub const PLATFORM_PREFIX: &str = "/_jkbase/";

/// Who is asking, which decides what "unsure" means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    /// The in-VM agent: it runs every backend, so it is never unsure and never gets
    /// [`Decision::Vm`].
    Vm,
    /// The host proxy: it answers only static files it can resolve with certainty, and leaves
    /// everything else to the VM ([`Decision::Vm`]).
    Edge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Other,
}

/// The parts of a request the decision reads.
#[derive(Clone, Copy, Debug)]
pub struct Request<'p, 'h> {
    pub caller: Caller,
    pub method: Method,
    /// The URI path, still percent-encoded, without the query.
    pub path: &'p str,
    /// Whether the request asks for a protocol upgrade (WebSocket and the like).
    pub upgrade: bool,
    /// The site the proxy says this request's host is bound to (`X-Jkbase-Site`, which the
    /// proxy strips from inbound requests, so it is trusted). See [`crate::select_site`].
    pub host_site: Option<&'h str>,
}

/// The VM agent's own control endpoints, under [`PLATFORM_PREFIX`]. Each is fenced to the
/// host and authenticates on its own; any other `/_jkbase/…` path is a tenant path in the VM
/// (a `[mail.inbound] route = "/_jkbase/mail"` the host POSTs to).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlEndpoint {
    Health,
    Db,
    DbBackup,
    DbRestore,
    DbQuery,
    DbSchema,
    DbStatus,
    DbRewriteCovers,
    Sync,
    ResyncClock,
    Logs,
    WrongPasswords,
}

impl ControlEndpoint {
    /// The endpoint at exactly `path`, if any.
    pub fn from_path(path: &str) -> Option<Self> {
        Some(match path.strip_prefix(PLATFORM_PREFIX)? {
            "health" => Self::Health,
            "db" => Self::Db,
            "db/backup" => Self::DbBackup,
            "db/restore" => Self::DbRestore,
            "db/query" => Self::DbQuery,
            "db/schema" => Self::DbSchema,
            "db/status" => Self::DbStatus,
            "db/rewrite-covers" => Self::DbRewriteCovers,
            "sync" => Self::Sync,
            "resync-clock" => Self::ResyncClock,
            "logs" => Self::Logs,
            "wrong-passwords" => Self::WrongPasswords,
            _ => return None,
        })
    }
}

/// Why the proxy leaves a request to the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmReason {
    /// Under [`PLATFORM_PREFIX`].
    Platform,
    /// A protocol upgrade.
    Upgrade,
    /// A method other than GET or HEAD.
    Method,
    /// A server route wins: the VM answers even when that server is not running, since only
    /// the VM knows whether it is (and may then fall through to a site).
    Server,
    /// A function route wins.
    Function,
}

/// Where a declined server route resumes the decision: the routes after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resume(usize);

/// Which tree a static answer comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaticRoot<'t> {
    /// A site: its files are under [`SiteEntry::dir_name`].
    Site(&'t SiteEntry),
    /// No site and no route took the path: the deployment root itself. It also holds the
    /// platform's `_`-prefixed files (`_servers/*.json` carries the app env, plus `_routes`,
    /// `_sites`, `_layers`, `_functions`…), so whoever resolves a probe here must refuse any
    /// path whose first component under the root starts with `_`.
    Image,
}

/// A static answer to resolve with a [`StaticWalk`].
#[derive(Clone, Copy, Debug)]
pub struct StaticTarget<'t, 'p> {
    pub root: StaticRoot<'t>,
    /// The path below the site's mount, still percent-encoded.
    pub rest: &'p str,
    /// The request's own path; a folder redirect is relative to it.
    pub client_path: &'p str,
    pub spa: bool,
    rules: &'t HeaderRules,
}

impl<'t> StaticTarget<'t, '_> {
    /// The tenant's own headers (name, value) for this answer, whatever its status: a browser
    /// applies `Cross-Origin-*` policies to a 404 page and a redirect too. They never name a
    /// header the server sets itself.
    pub fn headers(&self) -> Vec<(&'t str, &'t str)> {
        self.rules.for_path(self.rest)
    }

    /// Whether probes must refuse `_`-prefixed first components (see [`StaticRoot::Image`]).
    /// Inside a site they are legitimate (`_next/`, `_astro/`).
    pub fn block_internal(&self) -> bool {
        self.root == StaticRoot::Image
    }

    /// Start resolving this answer.
    pub fn walk(&self) -> (StaticWalk, Step) {
        StaticWalk::new(self.rest, self.client_path, self.spa)
    }
}

/// Who answers.
#[derive(Clone, Copy, Debug)]
pub enum Decision<'t, 'p> {
    /// One of the VM agent's own control endpoints ([`Caller::Vm`] only).
    Platform(ControlEndpoint),
    /// A server route. If that server is not running, continue with [`Tables::resume`].
    Server { name: &'t str, resume: Resume },
    /// A function: a route to it, or `/functions/{name}` (`legacy`). A function that isn't
    /// deployed is a 404 — never a fall-through to static, so a misspelled function name can't
    /// serve the static site or probe the deployment root.
    Function { name: &'p str, legacy: bool },
    /// An upgrade to a function route: functions are request/response only, so 426 (decided
    /// before any body is read).
    UpgradeRequired,
    /// A static answer.
    Static(StaticTarget<'t, 'p>),
    /// Leave it to the VM ([`Caller::Edge`] only).
    Vm(VmReason),
}

impl Tables {
    /// Decide who answers `req`.
    pub fn decide<'a>(&'a self, req: &Request<'a, '_>) -> Decision<'a, 'a> {
        if req.path.starts_with(PLATFORM_PREFIX) {
            match req.caller {
                Caller::Edge => return Decision::Vm(VmReason::Platform),
                Caller::Vm => {
                    if let Some(endpoint) = ControlEndpoint::from_path(req.path) {
                        return Decision::Platform(endpoint);
                    }
                }
            }
        }
        if req.caller == Caller::Edge {
            if req.upgrade {
                return Decision::Vm(VmReason::Upgrade);
            }
            if req.method == Method::Other {
                return Decision::Vm(VmReason::Method);
            }
        }
        self.decide_from(req, 0)
    }

    /// Continue after a [`Decision::Server`] whose server is not running: the routes after
    /// it, then `/functions/{name}`, then the static site — exactly as if that route had not
    /// matched.
    pub fn resume<'a>(&'a self, req: &Request<'a, '_>, resume: Resume) -> Decision<'a, 'a> {
        self.decide_from(req, resume.0)
    }

    /// Routes from index `first` on (most specific first), then the legacy function route,
    /// then the site.
    ///
    /// A route only takes a path that no MORE specific static site mounts: the deeper prefix
    /// wins and a tie goes to the route, so `"/" = server` still owns `/` (and a host's root
    /// site) while `[sites.games] prefix = "/games"` serves `/games/…` beside it.
    fn decide_from<'a>(&'a self, req: &Request<'a, '_>, first: usize) -> Decision<'a, 'a> {
        let path = req.path;
        let site = select_site(&self.sites, req.host_site, path);
        let outranked = |depth: usize| site.as_ref().is_some_and(|m| m.depth > depth);
        for (i, route) in self.routes.iter().enumerate().skip(first) {
            // Routes match by plain string prefix (a trailing `*` is decoration), not at a
            // segment boundary: `/api` takes `/apix` too.
            let prefix = route.prefix.trim_end_matches('*');
            if !path.starts_with(prefix) || outranked(prefix_depth(&route.prefix)) {
                continue;
            }
            return match route.kind {
                RouteKind::Server => self.server(req, &route.name, Resume(i + 1)),
                RouteKind::Function => function(req, &route.name, false),
            };
        }
        if let Some(name) = function_name(path)
            && !outranked(prefix_depth(LEGACY_FUNCTIONS_PREFIX))
        {
            return function(req, name, true);
        }
        Decision::Static(match site {
            Some(m) => StaticTarget {
                root: StaticRoot::Site(m.site),
                rest: m.rest,
                client_path: path,
                spa: m.site.spa,
                rules: &m.site.headers,
            },
            // The deployment root keeps the SPA fallback it has always had: a route-like path
            // gets the root's index.
            None => StaticTarget {
                root: StaticRoot::Image,
                rest: path,
                client_path: path,
                spa: true,
                rules: &self.root_headers,
            },
        })
    }

    fn server<'a>(&self, req: &Request<'_, '_>, name: &'a str, resume: Resume) -> Decision<'a, 'a> {
        match req.caller {
            Caller::Vm => Decision::Server { name, resume },
            Caller::Edge => Decision::Vm(VmReason::Server),
        }
    }
}

fn function<'a>(req: &Request<'_, '_>, name: &'a str, legacy: bool) -> Decision<'a, 'a> {
    match req.caller {
        Caller::Edge => Decision::Vm(VmReason::Function),
        Caller::Vm if req.upgrade => Decision::UpgradeRequired,
        Caller::Vm => Decision::Function { name, legacy },
    }
}

#[cfg(test)]
#[path = "decide_tests.rs"]
mod tests;

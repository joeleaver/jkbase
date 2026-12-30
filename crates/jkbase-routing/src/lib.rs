//! Who answers a tenant request: the platform's own endpoints, a server or function route, or a
//! static site file — the whole routing decision, in one place, so the in-VM agent and (later)
//! the host proxy cannot disagree (docs/static-edge-cdn-design.md, Part A, "Choosing who
//! answers").
//!
//! Pure: no I/O and no async runtime. The caller reads the tables and probes the filesystem;
//! this crate only decides.
//!
//! - [`tables`] parses `_routes.json` / `_sites.json` as TENANT input (a raw deploy upload can
//!   supply both): bounded size and entry counts, and a site name must be one plain path
//!   component before it ever names a directory. Deploy intake refuses a tree those rules
//!   refuse, and [`Tables::parse`] reports a refusal rather than an empty table; the in-VM
//!   agent alone parses as leniently as it always has (`parse_*_in_vm`).
//! - [`Tables::decide`] picks the answerer for a [`Request`]: the deeper prefix wins between a
//!   route and a site, a tie goes to the route, `/functions/{name}` counts as a route at
//!   `/functions`.
//! - [`StaticWalk`] resolves a static answer — the file, a folder's index, a folder redirect,
//!   the SPA page, 404 or 400 — by asking the caller to probe paths one at a time
//!   (sans-I/O), so the agent can probe with `canonicalize` and the proxy with `openat2`.
//!
//! - [`policy`] decides a resolved file's headers (Content-Type, Cache-Control, ranges and
//!   conditionals) from its name and the request alone, so both answer with the same headers.
//! - [`encoding`] says which files have compressed copies and which one a client takes.
//! - [`headers`] checks the response headers a site declares and picks a path's.
//!
//! [`Caller::Edge`] is the proxy's view: anything it cannot answer with certainty — the
//! `/_jkbase/` namespace, an upgrade, a method other than GET/HEAD, a route, a probe it is
//! unsure of — is [`Decision::Vm`], so the VM stays the correct fallback for everything.

mod decide;
pub mod encoding;
pub mod headers;
pub mod policy;
mod request_path;
mod select;
pub mod tables;
mod walk;

pub use decide::{
    Caller, ControlEndpoint, Decision, Method, PLATFORM_PREFIX, Request, Resume, StaticRoot,
    StaticTarget, VmReason,
};
pub use request_path::{PathError, SitePath};
pub use select::{
    LEGACY_FUNCTIONS_PREFIX, SiteMatch, function_name, mount, prefix_depth, same_domain,
    select_site,
};
pub use tables::{RouteEntry, RouteKind, SiteEntry, TableError, Tables};
pub use walk::{
    Found, INDEX_FILES, StaticAnswer, StaticWalk, Step, folder_location, has_asset_extension,
};

//! The static file rules, sans-I/O: which path to look at next, and what the answer is once
//! the caller has said what each path is.
//!
//! The caller drives a [`StaticWalk`]: each [`Step::Probe`] names a path under the site root;
//! the caller resolves it with its own checks (the agent: canonicalize, stay under the root,
//! refuse `_`-prefixed platform files at the image root; the proxy: `openat2` beneath the root
//! with no symlinks) and reports a [`Found`]. The walk ends in a [`Step::Answer`].
//!
//! The order, for a request path `p` (still percent-encoded) and whether the client asked for
//! a folder (`…/`):
//! 1. a `.`/`..` segment → 404; a malformed escape skips straight to the SPA step;
//! 2. `p` is a file and not asked for as a folder → that file (`file/` is not the file —
//!    Apache/nginx 404 it too);
//! 3. `p` is a folder holding one of [`INDEX_FILES`] → that index, or a redirect to `p/`
//!    when asked for without the slash, so the index's relative links resolve inside it;
//! 4. an SPA site, for a route-like path (not a build asset) → the root's index;
//! 5. otherwise 404, or 400 for a malformed path.

use crate::request_path::{PathError, SitePath};
use std::ffi::OsStr;
use std::path::Path;

/// A folder's index document, tried in this order — the root included. `.htm` and
/// `.shtml` are what legacy (Apache-era) sites use.
pub const INDEX_FILES: [&str; 3] = ["index.html", "index.htm", "index.shtml"];

/// What the caller found at a probed path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// A servable regular file.
    File,
    /// A folder.
    Dir,
    /// Nothing servable: missing, refused by the caller's checks, or another kind of file.
    Missing,
    /// The caller cannot tell with certainty (the proxy meeting a symlink): the walk stops
    /// with [`StaticAnswer::Vm`].
    Unsure,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Say what this path (relative to the site root) is, with [`StaticWalk::found`].
    Probe(SitePath),
    Answer(StaticAnswer),
}

/// How a static request is answered. The `File`, `FolderIndex` and `SpaIndex` paths are
/// always the path of the walk's last probe, which the caller found to be a file.
#[derive(Debug, PartialEq, Eq)]
pub enum StaticAnswer {
    /// The requested file, with the request's conditional and range headers.
    File(SitePath),
    /// The index of the requested folder, with the request's conditional and range headers.
    FolderIndex(SitePath),
    /// 301 to the folder form of the request; see [`folder_location`].
    FolderRedirect,
    /// The SPA fallback: the site root's index, a fresh document, so conditional and range
    /// headers meant for the missing path don't apply — serve it whole.
    SpaIndex(SitePath),
    NotFound,
    /// A malformed path (a bad `%` escape, or an escape decoding to `/` or NUL).
    BadRequest,
    /// A probe came back [`Found::Unsure`]: the VM decides.
    Vm,
}

#[derive(Clone, Copy, Debug)]
enum Stage {
    Target,
    DirIndex(usize),
    SpaIndex(usize),
    Done,
}

/// One static request's walk. See the module docs for the order.
#[derive(Debug)]
pub struct StaticWalk {
    parsed: Result<SitePath, PathError>,
    /// Whether the CLIENT asked for a folder.
    dir_form: bool,
    /// Whether a missing path that isn't a build asset gets the root's index.
    spa_fallback: bool,
    stage: Stage,
}

impl StaticWalk {
    /// Start a walk for `rest`, the path BELOW the site's mount (still percent-encoded), of a
    /// request whose own path is `client_path`. Whether the client asked for a folder is taken
    /// from the client's path, not the in-site one: a mounted site's own root arrives as `""`
    /// from `/play`. An empty client path (authority-form) names the root itself.
    pub fn new(rest: &str, client_path: &str, spa: bool) -> (Self, Step) {
        let parsed = SitePath::parse(rest);
        // A missing path that LOOKS like a build asset (`.wasm`/`.js`/`.css`/…, judged on the
        // DECODED name so `app%2Ejs` counts) 404s instead of getting the SPA page: serving
        // HTML in its place would let a client holding a stale index.html (old asset hash)
        // fetch HTML as wasm/js and break `instantiate`.
        let looks_like_asset = match &parsed {
            Ok(path) => path
                .last()
                .is_some_and(|n| has_asset_extension(Path::new(n))),
            Err(_) => has_asset_extension(Path::new(rest)),
        };
        let mut walk = Self {
            parsed,
            dir_form: client_path.is_empty() || client_path.ends_with('/'),
            spa_fallback: spa && !looks_like_asset,
            stage: Stage::Done,
        };
        // Decode before anything touches the filesystem. A dot segment is refused outright;
        // a malformed path never reaches the filesystem, but on an SPA site it may still be
        // a client route (`/tag/100%`, which browsers send unescaped), so it gets the app.
        let step = match &walk.parsed {
            Err(PathError::DotSegment) => Step::Answer(StaticAnswer::NotFound),
            Err(PathError::Malformed) => walk.spa(),
            Ok(path) => {
                let probe = path.clone();
                walk.stage = Stage::Target;
                Step::Probe(probe)
            }
        };
        (walk, step)
    }

    /// Report what the last [`Step::Probe`] found; returns the next step.
    pub fn found(&mut self, found: Found) -> Step {
        if found == Found::Unsure {
            self.stage = Stage::Done;
            return Step::Answer(StaticAnswer::Vm);
        }
        let Ok(path) = &self.parsed else {
            // Only the SPA step probes a malformed request.
            return self.spa_found(found);
        };
        match self.stage {
            Stage::Target => match found {
                Found::File if !self.dir_form => self.done(StaticAnswer::File(path.clone())),
                Found::Dir => self.dir_index(0),
                _ => self.spa(),
            },
            Stage::DirIndex(i) => match found {
                Found::File if !self.dir_form => self.done(StaticAnswer::FolderRedirect),
                Found::File => self.done(StaticAnswer::FolderIndex(path.join(INDEX_FILES[i]))),
                _ => self.dir_index(i + 1),
            },
            Stage::SpaIndex(_) | Stage::Done => self.spa_found(found),
        }
    }

    fn dir_index(&mut self, i: usize) -> Step {
        let Ok(path) = &self.parsed else {
            return self.spa();
        };
        match INDEX_FILES.get(i) {
            Some(name) => {
                let probe = path.join(name);
                self.stage = Stage::DirIndex(i);
                Step::Probe(probe)
            }
            None => self.spa(),
        }
    }

    /// The SPA step: probe the root's index files, if the fallback applies.
    fn spa(&mut self) -> Step {
        if self.spa_fallback {
            self.spa_index(0)
        } else {
            self.last_resort()
        }
    }

    fn spa_index(&mut self, i: usize) -> Step {
        match INDEX_FILES.get(i) {
            Some(name) => {
                self.stage = Stage::SpaIndex(i);
                Step::Probe(SitePath::root().join(name))
            }
            None => self.last_resort(),
        }
    }

    fn spa_found(&mut self, found: Found) -> Step {
        match self.stage {
            Stage::SpaIndex(i) if found == Found::File => self.done(StaticAnswer::SpaIndex(
                SitePath::root().join(INDEX_FILES[i]),
            )),
            Stage::SpaIndex(i) => self.spa_index(i + 1),
            // A report with no probe outstanding: the caller broke the protocol. Nothing was
            // located, so nothing is served.
            _ => {
                debug_assert!(false, "StaticWalk::found called with no probe outstanding");
                self.done(StaticAnswer::NotFound)
            }
        }
    }

    fn last_resort(&mut self) -> Step {
        let answer = match self.parsed {
            Ok(_) => StaticAnswer::NotFound,
            Err(_) => StaticAnswer::BadRequest,
        };
        self.done(answer)
    }

    fn done(&mut self, answer: StaticAnswer) -> Step {
        self.stage = Stage::Done;
        Step::Answer(answer)
    }
}

/// The `Location` of a [`StaticAnswer::FolderRedirect`]: the relative reference
/// `./<last segment>/`, copied still-encoded from the request, query kept. It resolves
/// against the URL the client actually used, so a site's mount prefix (and any path the
/// proxy saw) is kept without the server reconstructing it, and a `./` relative path can't
/// name another scheme or host — no open redirect.
pub fn folder_location(client_path: &str, query: Option<&str>) -> String {
    let last = client_path.rsplit('/').next().unwrap_or_default();
    let mut location = format!("./{last}/");
    if let Some(q) = query {
        location.push('?');
        location.push_str(q);
    }
    location
}

/// Does the request path name a build asset (a known non-HTML content extension)?
/// Used to suppress the SPA index.html fallback for a missing asset — serving HTML as
/// `application/wasm`/`javascript` breaks the client. HTML/dotless/unknown extensions
/// stay eligible for the fallback (real client-side routes). Case-insensitive: legacy
/// sites (and anything authored on Windows/macOS) carry `.JS`/`.PNG`.
pub fn has_asset_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase);
    matches!(
        ext.as_deref(),
        Some(
            "js" | "mjs"
                | "wasm"
                | "css"
                | "json"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "svg"
                | "ico"
                | "woff"
                | "woff2"
                | "ttf"
                | "txt"
                | "xml"
                | "pdf"
                | "map"
        )
    )
}

#[cfg(test)]
#[path = "walk_tests.rs"]
mod tests;

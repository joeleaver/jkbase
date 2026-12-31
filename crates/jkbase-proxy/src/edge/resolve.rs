//! The edge's own answer to a static request, worked out from the host's copy of the
//! deployment the project SERVES (the version table, never `live`), with the same routing
//! decision and file rules as the in-VM agent (`jkbase_routing`). Synchronous, blocking file
//! I/O: the edge runs it as a job on its read pool, charged to the project (`disk.rs`).
//!
//! Anything the edge can't answer with certainty is [`Resolved::Vm`]: no tree for the served
//! version, a routing table it refuses, a route, a symlink, an unusual entry. The VM stays the
//! correct fallback for everything.

use super::beneath::{self, Entry};
use super::copies::{self, Found as Known, IndexCache};
use super::disk::TenantFile;
use super::request::EdgeRequest;
use super::tables::TableCache;
use hyper::StatusCode;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use jkbase_common::served_deployment::ServedDeployment;
use jkbase_routing::encoding::{Encoding, compressible};
use jkbase_routing::policy::{
    Conditionals, RangeOutcome, cache_control, guess_mime, not_modified, parse_range, range_applies,
};
use jkbase_routing::tables::MAX_TABLE_BYTES;
use jkbase_routing::{
    Caller, Decision, Found, Request, SitePath, StaticAnswer, StaticRoot, StaticTarget, Step,
    Tables, VmReason, folder_location,
};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

/// Why the edge leaves a request to the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Declined {
    /// No tree for the served version (pruned, or an id the edge refuses to look up).
    NoTree,
    /// `_routes.json` / `_sites.json` refused, or not readable with certainty.
    Tables,
    /// The routing decision itself (a route, a method, an upgrade, …).
    Routing(VmReason),
    /// A probe met something uncertain: a symlink, a mount, an unexpected entry.
    Unsure,
}

pub(crate) enum Resolved {
    Vm(Declined),
    Answer(EdgeAnswer),
}

/// A complete edge answer: status, headers (Content-Length included) and body.
#[derive(Debug)]
pub(crate) struct EdgeAnswer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: AnswerBody,
}

#[derive(Debug)]
pub(crate) enum AnswerBody {
    /// No body: a 304, a 416, or any answer to HEAD.
    Empty,
    Text(&'static str),
    /// `len` bytes of `file` from `start`.
    File {
        file: TenantFile,
        start: u64,
        len: u64,
    },
}

impl AnswerBody {
    pub(crate) fn len(&self) -> u64 {
        match self {
            Self::Empty => 0,
            Self::Text(t) => t.len() as u64,
            Self::File { len, .. } => *len,
        }
    }
}

/// Whether `id` can name a project's folder: one plain component. Project ids are platform
/// slugs; this refuses anything else outright rather than rely on `RESOLVE_BENEATH` alone.
fn plain_component(id: &str) -> bool {
    !id.is_empty() && id != "." && id != ".." && !id.bytes().any(|b| b == b'/' || b == 0)
}

/// What the edge keeps in memory to answer from.
pub(crate) struct Sources<'a> {
    pub(crate) tables: &'a TableCache,
    /// `None`: files are sent as they are.
    pub(crate) indexes: Option<&'a IndexCache>,
}

/// Resolve `req` for `project_id`, serving `served`, from the hosting root `hosting`.
pub(crate) fn resolve(
    hosting: BorrowedFd<'_>,
    from: &Sources<'_>,
    project_id: &str,
    served: &ServedDeployment,
    req: &EdgeRequest,
) -> Resolved {
    if !plain_component(project_id) {
        return Resolved::Vm(Declined::NoTree);
    }
    let tree = format!("{project_id}/deployments/v{}", served.version);
    let Some(root) = beneath::open_dir(hosting, &tree) else {
        return Resolved::Vm(Declined::NoTree);
    };
    let id = &served.deployment_id;
    let known = from.tables.get(id).unwrap_or_else(|| {
        let (tables, bytes) = load_tables(root.as_fd());
        let tables = tables.map(Arc::new);
        from.tables.put(id, tables.clone(), bytes);
        tables
    });
    let Some(tables) = known else {
        return Resolved::Vm(Declined::Tables);
    };
    let target = match decide(&tables, req) {
        Ok(target) => target,
        Err(why) => return Resolved::Vm(why),
    };
    let copies = from.indexes.and_then(|cache| {
        Some(copies::Source {
            cache,
            hosting,
            project_id,
            deployment_id: id,
            version: served.version,
            tree: beneath::tree_id(root.as_fd()).ok()?,
        })
    });
    let (site_dir, label) = match target.root {
        StaticRoot::Site(site) => {
            let name = site.dir_name();
            match beneath::open_dir(root.as_fd(), &name) {
                Some(fd) => (fd, name),
                None => return Resolved::Vm(Declined::Unsure),
            }
        }
        StaticRoot::Image => (root, String::new()),
    };
    let ctx = FileCtx {
        served,
        label: &label,
        req,
        copies,
    };
    let mut resolved = walk(site_dir, target.walk(), target.block_internal(), &ctx);
    if let Resolved::Answer(answer) = &mut resolved {
        // The site's own headers, on every status, as the agent adds them. Checked when the
        // table was parsed; one hyper refuses anyway is left out.
        for (name, value) in target.headers() {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                answer.headers.insert(name, value);
            }
        }
    }
    resolved
}

/// Why the edge leaves `req` to the VM, when the deployment's tables are at hand and say so: no
/// I/O, so the app's own requests cost no turn on the read pool.
pub(crate) fn declined_by_known(
    cache: &TableCache,
    served: &ServedDeployment,
    req: &EdgeRequest,
) -> Option<Declined> {
    match cache.get(&served.deployment_id)? {
        Some(tables) => decide(&tables, req).err(),
        None => Some(Declined::Tables),
    }
}

/// Whether the deployment is known to have an app beside its files: a route to a server or a
/// function. A function reached only at `/functions/<name>` isn't in the tables, so it doesn't count.
pub(crate) fn has_app(cache: &TableCache, served: &ServedDeployment) -> bool {
    matches!(cache.get(&served.deployment_id), Some(Some(t)) if !t.routes.is_empty())
}

fn decide<'t>(tables: &'t Tables, req: &'t EdgeRequest) -> Result<StaticTarget<'t, 't>, Declined> {
    let request = Request {
        caller: Caller::Edge,
        method: req.method,
        path: &req.path,
        upgrade: req.upgrade,
        host_site: req.host_site.as_deref(),
    };
    match tables.decide(&request) {
        Decision::Static(target) => Ok(target),
        Decision::Vm(reason) => Err(Declined::Routing(reason)),
        // Only `Caller::Vm` gets these; treat one as "not certain".
        _ => Err(Declined::Unsure),
    }
}

/// The tables ([`parse_tables`]) and the bytes read for them.
fn load_tables(root: BorrowedFd<'_>) -> (Option<Tables>, usize) {
    let read = |name| beneath::read_small(root, name, MAX_TABLE_BYTES);
    let (Ok(routes), Ok(sites)) = (read("_routes.json"), read("_sites.json")) else {
        return (None, 0);
    };
    let bytes = [&routes, &sites].map(|t| t.as_ref().map_or(0, Vec::len));
    let tables = parse_tables(root, routes.as_deref(), sites.as_deref());
    (tables, bytes.iter().sum())
}

/// Both routing tables, strictly, minus the sites whose folder the tree doesn't have (as the
/// agent drops them). `None` when a table is refused or a site folder isn't certain.
fn parse_tables(
    root: BorrowedFd<'_>,
    routes: Option<&[u8]>,
    sites: Option<&[u8]>,
) -> Option<Tables> {
    let mut tables = Tables::parse(routes, sites).ok()?;
    tables
        .retain_sites(
            |site| match beneath::lookup(root, [OsStr::new(&site.dir_name())]) {
                Entry::Dir(_) => Ok(true),
                Entry::Missing => Ok(false),
                Entry::File(..) | Entry::Unsure => Err(()),
            },
        )
        .ok()?;
    Some(tables)
}

/// What every file answer of one request shares.
struct FileCtx<'a> {
    served: &'a ServedDeployment,
    /// The site folder (`_site_<name>`), or empty for the deployment root.
    label: &'a str,
    req: &'a EdgeRequest,
    /// `None`: no compressed copies.
    copies: Option<copies::Source<'a>>,
}

impl FileCtx<'_> {
    /// What is known of the file at `path`, of a kind that may have copies.
    fn known(&self, path: &SitePath, size: u64) -> Option<Known> {
        let label = Some(self.label.as_bytes()).filter(|l| !l.is_empty());
        let parts = path.segments().map(OsStr::as_encoded_bytes);
        self.copies
            .as_ref()?
            .find(label.into_iter().chain(parts), size)
    }
}

fn walk(
    dir: OwnedFd,
    (mut walk, mut step): (jkbase_routing::StaticWalk, Step),
    block_internal: bool,
    ctx: &FileCtx<'_>,
) -> Resolved {
    let mut last_file: Option<(SitePath, File, u64)> = None;
    let answer = loop {
        match step {
            Step::Probe(path) => {
                let found = probe(dir.as_fd(), &path, block_internal, &mut last_file);
                step = walk.found(found);
            }
            Step::Answer(answer) => break answer,
        }
    };
    let file_answer = |conds: Conditionals<'_>, last: Option<(SitePath, File, u64)>| match last {
        Some((path, file, size)) => Resolved::Answer(file_response(ctx, &path, file, size, &conds)),
        // The walk names a file only after a probe found one.
        None => Resolved::Vm(Declined::Unsure),
    };
    match answer {
        StaticAnswer::File(_) | StaticAnswer::FolderIndex(_) => {
            file_answer(ctx.req.conds.borrowed(), last_file)
        }
        // A fresh document: the conditional and range headers meant for the missing path
        // don't apply.
        StaticAnswer::SpaIndex(_) => file_answer(Conditionals::default(), last_file),
        StaticAnswer::FolderRedirect => Resolved::Answer(folder_redirect(
            &ctx.req.path,
            ctx.req.query.as_deref(),
            ctx.req.head,
        )),
        StaticAnswer::NotFound => Resolved::Answer(plain(StatusCode::NOT_FOUND, ctx.req.head)),
        StaticAnswer::BadRequest => Resolved::Answer(plain(StatusCode::BAD_REQUEST, ctx.req.head)),
        StaticAnswer::Vm => Resolved::Vm(Declined::Unsure),
    }
}

/// What `path` is beneath the site folder. At the deployment root, a first component starting
/// with `_` is a platform file (`_servers/*.json` carries the app's env) and is never served.
fn probe(
    dir: BorrowedFd<'_>,
    path: &SitePath,
    block_internal: bool,
    last_file: &mut Option<(SitePath, File, u64)>,
) -> Found {
    if block_internal
        && path
            .segments()
            .next()
            .is_some_and(|s| s.as_encoded_bytes().starts_with(b"_"))
    {
        return Found::Missing;
    }
    match beneath::lookup(dir, path.segments()) {
        Entry::File(file, size) => {
            *last_file = Some((path.clone(), file, size));
            Found::File
        }
        Entry::Dir(_) => Found::Dir,
        Entry::Missing => Found::Missing,
        Entry::Unsure => Found::Unsure,
    }
}

/// The `ETag` of a file whose content hash isn't known (design, "Headers"): deployment id, size and
/// path. A file's own mtime is tenant-chosen (and repeated by a reproducible build), so it can't
/// tell versions apart; the deployment id is never reused.
fn etag(ctx: &FileCtx<'_>, path: &SitePath, size: u64) -> String {
    let mut h = Sha256::new();
    h.update(ctx.label.as_bytes());
    for seg in path.segments() {
        h.update(b"/");
        h.update(seg.as_encoded_bytes());
    }
    let path_hash = h.finalize();
    let id: String = ctx.served.deployment_id.chars().take(16).collect();
    format!("\"{id}-{size:x}-{}\"", hex8(&path_hash))
}

/// The `ETag` of content whose hash is known: the same in every version that has it, and another
/// one for each encoding, as a validator names the bytes sent.
fn content_etag(known: &Known, encoding: Option<Encoding>) -> String {
    let hash = copies::hex(&known.content()[..16]);
    match encoding {
        Some(e) => format!("\"{hash}-{}\"", e.suffix()),
        None => format!("\"{hash}\""),
    }
}

fn hex8(bytes: &[u8]) -> String {
    bytes.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// A located file: 200, 206/416 (Range) or 304 (conditional), with the agent's headers except
/// the validators: `ETag` (above) and `Last-Modified`, the activation time.
///
/// Compressed if the client accepts it and there is a copy. A range is of the file as it is: with
/// an `If-Range`, only for a client that holds that. It can't take one for the other, as each has
/// its own `ETag`, and a compressed answer has no `Last-Modified`, which would be the same for both.
fn file_response(
    ctx: &FileCtx<'_>,
    path: &SitePath,
    file: File,
    size: u64,
    conds: &Conditionals<'_>,
) -> EdgeAnswer {
    let name = path.under(Path::new(""));
    let may_have_copies = ctx.copies.is_some() && compressible(&name);
    let known = may_have_copies.then(|| ctx.known(path, size)).flatten();
    let plain_etag = match &known {
        Some(known) => content_etag(known, None),
        None => etag(ctx, path, size),
    };
    let activated = ctx.served.activated_at;
    let range = (conds.range)
        .filter(|_| range_applies(conds, &plain_etag, activated))
        .map_or(RangeOutcome::Full, |spec| parse_range(spec, size));
    let copy = (known.as_ref())
        .filter(|_| range == RangeOutcome::Full)
        // Who still has the file as it is keeps it.
        .filter(|_| !not_modified(conds, &plain_etag, activated))
        .and_then(|known| {
            let (encoding, len) = ctx.req.accept.choose(known.copies())?;
            Some((encoding, known.open(encoding)?, len, known))
        });

    let mut headers = HeaderMap::new();
    let set = |h: &mut HeaderMap, k: HeaderName, v: &str| {
        if let Ok(v) = HeaderValue::from_str(v) {
            h.insert(k, v);
        }
    };
    set(&mut headers, header::CONTENT_TYPE, guess_mime(&name));
    set(&mut headers, header::CACHE_CONTROL, cache_control(&name));
    if may_have_copies {
        // Also before there is a copy: a cache mustn't hold on to the answer for everyone.
        set(&mut headers, header::VARY, "Accept-Encoding");
    }
    let etag = match &copy {
        Some((encoding, _, _, known)) => {
            set(&mut headers, header::CONTENT_ENCODING, encoding.token());
            content_etag(known, Some(*encoding))
        }
        None => {
            set(
                &mut headers,
                header::LAST_MODIFIED,
                &httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(activated)),
            );
            set(&mut headers, header::ACCEPT_RANGES, "bytes");
            plain_etag
        }
    };
    set(&mut headers, header::ETAG, &etag);

    if not_modified(conds, &etag, activated) {
        // The `ETag` says which; a cache mustn't put this on what it has.
        headers.remove(header::CONTENT_ENCODING);
        return finish(
            StatusCode::NOT_MODIFIED,
            headers,
            AnswerBody::Empty,
            0,
            ctx.req.head,
        );
    }
    let (status, file, start, len) = match (range, copy) {
        (RangeOutcome::Partial { start, end }, _) => {
            set(
                &mut headers,
                header::CONTENT_RANGE,
                &format!("bytes {start}-{end}/{size}"),
            );
            (StatusCode::PARTIAL_CONTENT, file, start, end - start + 1)
        }
        (RangeOutcome::Unsatisfiable, _) => {
            // The agent's 416 carries only these two.
            let mut h = HeaderMap::new();
            set(&mut h, header::ACCEPT_RANGES, "bytes");
            set(&mut h, header::CONTENT_RANGE, &format!("bytes */{size}"));
            return finish(
                StatusCode::RANGE_NOT_SATISFIABLE,
                h,
                AnswerBody::Empty,
                0,
                ctx.req.head,
            );
        }
        (RangeOutcome::Full, Some((_, copy, len, _))) => (StatusCode::OK, copy, 0, len),
        (RangeOutcome::Full, None) => (StatusCode::OK, file, 0, size),
    };
    let body = AnswerBody::File {
        file: TenantFile::new(file),
        start,
        len,
    };
    finish(status, headers, body, len, ctx.req.head)
}

/// Set `Content-Length` to `len` and drop the body for HEAD (the length stays: it is what a
/// GET would send).
fn finish(
    status: StatusCode,
    mut headers: HeaderMap,
    body: AnswerBody,
    len: u64,
    head: bool,
) -> EdgeAnswer {
    // A 304 carries no body and no Content-Length (the agent sends none either).
    if status != StatusCode::NOT_MODIFIED {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    }
    EdgeAnswer {
        status,
        headers,
        body: if head { AnswerBody::Empty } else { body },
    }
}

/// 301 to the folder form of the client's own URL, as the agent sends it.
fn folder_redirect(client_path: &str, query: Option<&str>, head: bool) -> EdgeAnswer {
    let Ok(location) = HeaderValue::from_str(&folder_location(client_path, query)) else {
        return plain(StatusCode::NOT_FOUND, head);
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::LOCATION, location);
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    let body = "301 Moved Permanently";
    finish(
        StatusCode::MOVED_PERMANENTLY,
        headers,
        AnswerBody::Text(body),
        body.len() as u64,
        head,
    )
}

/// A bodied status as the agent sends it (`404 Not Found`, no Content-Type).
fn plain(status: StatusCode, head: bool) -> EdgeAnswer {
    let body = match status {
        StatusCode::BAD_REQUEST => "400 Bad Request",
        _ => "404 Not Found",
    };
    finish(
        status,
        HeaderMap::new(),
        AnswerBody::Text(body),
        body.len() as u64,
        head,
    )
}

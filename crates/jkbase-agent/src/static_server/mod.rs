//! The in-VM static file server: a site's (or the image root's) files over HTTP, for an
//! untrusted client. `jkbase_routing::StaticWalk` decides which paths to look at and what
//! the answer is; this module resolves each path on disk and builds the response.
//! `jkbase_routing::policy` (shared with the host proxy) decides headers from the resolved name.

use anyhow::Result;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header::{HeaderName, HeaderValue};
use hyper::{HeaderMap, Request, Response, StatusCode, Uri};
use jkbase_routing::policy::{
    Conditionals, RangeOutcome, cache_control, guess_mime, not_modified, parse_range, range_applies,
};
use jkbase_routing::{Found, StaticAnswer, StaticTarget, StaticWalk, Step, folder_location};
use std::fs::Metadata;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// The conditional / range request headers a static GET honors. Cloned out of the
/// request so it can cross the `serve_static` / SPA-fallback boundary cheaply.
#[derive(Default)]
pub struct ReqConds {
    range: Option<String>,
    if_none_match: Option<String>,
    if_modified_since: Option<String>,
    if_range: Option<String>,
}

impl ReqConds {
    pub fn from_headers(h: &HeaderMap) -> Self {
        let get = |name: &str| {
            h.get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        Self {
            range: get("range"),
            if_none_match: get("if-none-match"),
            if_modified_since: get("if-modified-since"),
            if_range: get("if-range"),
        }
    }

    fn borrowed(&self) -> Conditionals<'_> {
        Conditionals {
            range: self.range.as_deref(),
            if_none_match: self.if_none_match.as_deref(),
            if_modified_since: self.if_modified_since.as_deref(),
            if_range: self.if_range.as_deref(),
        }
    }
}

pub async fn handle_static(
    root: &Path,
    req: Request<hyper::body::Incoming>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let conds = ReqConds::from_headers(req.headers());
    let uri = req.uri();
    // The image-root fallthrough: block `_`-prefixed top-level entries (host-internal
    // control files). The site variant below does NOT block them.
    serve_static(root, uri.path(), uri, true, true, &conds).await
}

/// Serve `path` (the URI path BELOW the site's mount, still percent-encoded) from a
/// site rooted at `root`. `client` is the request URI as the client sent it — mount
/// prefix included — which the trailing-slash redirect is relative to.
pub async fn handle_static_with_path(
    root: &Path,
    path: &str,
    client: &Uri,
    spa: bool,
    conds: &ReqConds,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    serve_static(root, path, client, spa, false, conds).await
}

/// Add the site's own headers to its answer, whatever the status ([`StaticTarget::headers`]).
pub fn add_headers<B>(mut resp: Response<B>, target: &StaticTarget<'_, '_>) -> Response<B> {
    for (name, value) in target.headers() {
        // Checked when the table was parsed; one hyper refuses anyway is left out.
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            resp.headers_mut().insert(name, value);
        }
    }
    resp
}

async fn serve_static(
    root: &Path,
    path: &str,
    client: &Uri,
    spa: bool,
    block_internal: bool,
    conds: &ReqConds,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    let Ok(root) = tokio::fs::canonicalize(root).await else {
        return Ok(not_found());
    };
    let (mut walk, mut step) = StaticWalk::new(path, client.path(), spa);
    // The file the last probe found; every answer that serves a file names that probe.
    let mut last_file: Option<(PathBuf, Metadata)> = None;
    let answer = loop {
        match step {
            Step::Probe(site_path) => {
                let found = match locate(&root, &site_path.under(&root), block_internal).await {
                    Some(Located::File(file, meta)) => {
                        last_file = Some((file, meta));
                        Found::File
                    }
                    Some(Located::Dir) => Found::Dir,
                    None => Found::Missing,
                };
                step = walk.found(found);
            }
            Step::Answer(answer) => break answer,
        }
    };
    Ok(match (answer, &last_file) {
        (StaticAnswer::File(_) | StaticAnswer::FolderIndex(_), Some((file, meta))) => {
            serve_file(file, meta, conds).await
        }
        (StaticAnswer::SpaIndex(_), Some((file, meta))) => {
            serve_file(file, meta, &ReqConds::default()).await
        }
        (StaticAnswer::FolderRedirect, _) => redirect_to_folder(client),
        (StaticAnswer::BadRequest, _) => plain(StatusCode::BAD_REQUEST),
        // `NotFound`; and `Vm`, which only a probe answered `Found::Unsure` can produce — this
        // resolver is never unsure; and a file answer with no file found, which the walk never
        // gives.
        _ => not_found(),
    })
}

/// What a request path resolved to, after every check: a canonical path inside the root.
enum Located {
    File(PathBuf, Metadata),
    Dir,
}

/// Resolve `path` under the canonical `root`: follow symlinks, then refuse anything that
/// lands outside the root, and (when `block_internal`) anything whose first component
/// under the root is `_`-prefixed. Checking the RESOLVED path defeats `//`, `./`,
/// `dir/../` and symlink detours a raw request string could use. `None` = not servable.
async fn locate(root: &Path, path: &Path, block_internal: bool) -> Option<Located> {
    let canonical = tokio::fs::canonicalize(path).await.ok()?;
    let rel = canonical.strip_prefix(root).ok()?;
    if block_internal
        && rel
            .components()
            .next()
            .is_some_and(|c| c.as_os_str().as_bytes().starts_with(b"_"))
    {
        return None;
    }
    let meta = tokio::fs::metadata(&canonical).await.ok()?;
    if meta.is_file() {
        Some(Located::File(canonical, meta))
    } else if meta.is_dir() {
        Some(Located::Dir)
    } else {
        None
    }
}

/// 301 to the folder form of the client's own URL, query kept ([`folder_location`]).
fn redirect_to_folder(client: &Uri) -> Response<Full<Bytes>> {
    let Ok(location) = HeaderValue::from_str(&folder_location(client.path(), client.query()))
    else {
        return not_found();
    };
    Response::builder()
        .status(StatusCode::MOVED_PERMANENTLY)
        .header("Location", location)
        // Bounded, so a folder later replaced by a file isn't redirected forever.
        .header("Cache-Control", "public, max-age=3600")
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from("301 Moved Permanently")))
        .unwrap()
}

/// Serve a located file: 200, 206/416 (Range) or 304 (conditional). An I/O error
/// reading it is a 404.
async fn serve_file(canonical: &Path, meta: &Metadata, conds: &ReqConds) -> Response<Full<Bytes>> {
    match file_response(canonical, meta, conds).await {
        Ok(resp) => resp,
        Err(_) => not_found(),
    }
}

async fn file_response(
    canonical: &Path,
    meta: &Metadata,
    conds: &ReqConds,
) -> Result<Response<Full<Bytes>>> {
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Cheap validator from mtime+size (no per-request content hash) — the standard
    // static-file etag. Strong form; a rebuild/redeploy changes mtime ⇒ new etag.
    let etag = format!("\"{mtime:x}-{size:x}\"");
    let last_modified = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(mtime));
    let mime = guess_mime(canonical);
    // Freshness policy from the resolved name: hashed assets are immutable-forever, HTML
    // must revalidate (pick up redeploys), everything else gets a short max-age. Echoed
    // on 200/206/304 alike so a revalidation carries the same policy a full GET would.
    let cache = cache_control(canonical);

    // Conditional GET: If-None-Match (precedence) then If-Modified-Since → 304.
    let conds = conds.borrowed();
    if not_modified(&conds, &etag, mtime) {
        return Ok(
            base_headers(StatusCode::NOT_MODIFIED, mime, &etag, &last_modified, cache)
                .body(Full::new(Bytes::new()))
                .unwrap(),
        );
    }

    // Range → 206 (read only the requested slice) / 416, unless an `If-Range` names another
    // version of the file: then the whole file.
    if let Some(spec) = conds.range
        && range_applies(&conds, &etag, mtime)
    {
        match parse_range(spec, size) {
            RangeOutcome::Partial { start, end } => {
                let slice = read_slice(canonical, start, end).await?;
                return Ok(base_headers(
                    StatusCode::PARTIAL_CONTENT,
                    mime,
                    &etag,
                    &last_modified,
                    cache,
                )
                .header("Content-Range", format!("bytes {start}-{end}/{size}"))
                .body(Full::new(Bytes::from(slice)))
                .unwrap());
            }
            RangeOutcome::Unsatisfiable => {
                return Ok(Response::builder()
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header("Accept-Ranges", "bytes")
                    .header("Content-Range", format!("bytes */{size}"))
                    .body(Full::new(Bytes::new()))
                    .unwrap());
            }
            RangeOutcome::Full => {}
        }
    }

    let content = tokio::fs::read(canonical).await?;
    Ok(
        base_headers(StatusCode::OK, mime, &etag, &last_modified, cache)
            .body(Full::new(Bytes::from(content)))
            .unwrap(),
    )
}

/// A response builder carrying the headers every representation shares: Content-Type,
/// the cache validators (ETag, Last-Modified), the freshness policy (`Cache-Control`),
/// and `Accept-Ranges: bytes`.
fn base_headers(
    status: StatusCode,
    mime: &str,
    etag: &str,
    last_modified: &str,
    cache_control: &str,
) -> hyper::http::response::Builder {
    Response::builder()
        .status(status)
        .header("Content-Type", mime)
        .header("ETag", etag)
        .header("Last-Modified", last_modified)
        .header("Cache-Control", cache_control)
        .header("Accept-Ranges", "bytes")
}

/// Read the inclusive byte range `[start, end]` of `path` without buffering the whole
/// file (seek + bounded read).
async fn read_slice(path: &Path, start: u64, end: u64) -> Result<Vec<u8>> {
    let mut f = tokio::fs::File::open(path).await?;
    f.seek(std::io::SeekFrom::Start(start)).await?;
    let len = (end - start + 1) as usize;
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf).await?;
    Ok(buf)
}

fn not_found() -> Response<Full<Bytes>> {
    plain(StatusCode::NOT_FOUND)
}

/// A bodied status with its canonical reason, e.g. `404 Not Found`.
fn plain(status: StatusCode) -> Response<Full<Bytes>> {
    let body = format!(
        "{} {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or_default()
    );
    Response::builder()
        .status(status)
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

#[cfg(test)]
mod tests;

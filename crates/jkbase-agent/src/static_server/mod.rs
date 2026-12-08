//! The in-VM static file server: a site's (or the image root's) files over HTTP, for an
//! untrusted client. `request_path` turns the URI path into a path under the root;
//! `policy` decides headers from the resolved name.

mod policy;
mod request_path;

use anyhow::Result;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::header::HeaderValue;
use hyper::{HeaderMap, Request, Response, StatusCode, Uri};
use policy::{
    RangeOutcome, cache_control, guess_mime, has_asset_extension, not_modified, parse_range,
};
use request_path::{PathError, SitePath};
use std::fs::Metadata;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// A folder's index document, tried in this order — the root included. `.htm` and
/// `.shtml` are what legacy (Apache-era) sites use.
const INDEX_FILES: [&str; 3] = ["index.html", "index.htm", "index.shtml"];

/// The conditional / range request headers a static GET honors. Cloned out of the
/// request so it can cross the `serve_static` / SPA-fallback boundary cheaply.
#[derive(Default)]
pub struct ReqConds {
    range: Option<String>,
    if_none_match: Option<String>,
    if_modified_since: Option<String>,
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

async fn serve_static(
    root: &Path,
    path: &str,
    client: &Uri,
    spa: bool,
    block_internal: bool,
    conds: &ReqConds,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    // Decode before anything touches the filesystem. A dot segment is refused outright;
    // a malformed path never reaches the filesystem, but on an SPA site it may still be
    // a client route (`/tag/100%`, which browsers send unescaped), so it gets the app.
    let parsed = SitePath::parse(path);
    if parsed == Err(PathError::DotSegment) {
        return Ok(not_found());
    }
    let Ok(root) = tokio::fs::canonicalize(root).await else {
        return Ok(not_found());
    };
    // Whether the CLIENT asked for a folder (`/sub/`). Taken from the client's path, not
    // the in-site one: a mounted site's own root arrives here as `""` from `/play`. An
    // empty client path (authority-form) names the root itself.
    let dir_form = client.path().is_empty() || client.path().ends_with('/');

    if let Ok(site_path) = &parsed {
        match locate(&root, &site_path.under(&root), block_internal).await {
            // `file/` is not the file (Apache/nginx 404 it too): fall through.
            Some(Located::File(file, meta)) if !dir_form => {
                return Ok(serve_file(&file, &meta, conds).await);
            }
            Some(Located::Dir(dir)) => {
                if let Some((index, meta)) = find_index(&root, &dir, block_internal).await {
                    // `/sub` → `/sub/`, so the index's relative links resolve inside it.
                    if !dir_form {
                        return Ok(redirect_to_folder(client));
                    }
                    return Ok(serve_file(&index, &meta, conds).await);
                }
            }
            _ => {}
        }
    }

    // SPA fallback serves the root index for a route-like path so client-side routing
    // resolves. A missing path that LOOKS like a build asset (`.wasm`/`.js`/`.css`/…,
    // judged on the DECODED name so `app%2Ejs` counts) 404s instead: serving HTML in its
    // place would let a client holding a stale index.html (old asset hash) fetch HTML as
    // wasm/js and break `instantiate`. The fallback is a fresh document, so
    // conditional/range headers meant for the missing asset don't apply — serve it whole.
    let looks_like_asset = match &parsed {
        Ok(site_path) => site_path
            .last()
            .is_some_and(|name| has_asset_extension(Path::new(name))),
        Err(_) => has_asset_extension(Path::new(path)),
    };
    if spa
        && !looks_like_asset
        && let Some((index, meta)) = find_index(&root, &root, block_internal).await
    {
        return Ok(serve_file(&index, &meta, &ReqConds::default()).await);
    }
    Ok(match parsed {
        Ok(_) => not_found(),
        Err(_) => plain(StatusCode::BAD_REQUEST),
    })
}

/// What a request path resolved to, after every check: a canonical path inside the root.
enum Located {
    File(PathBuf, Metadata),
    Dir(PathBuf),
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
        Some(Located::Dir(canonical))
    } else {
        None
    }
}

/// The first of [`INDEX_FILES`] in `dir` that resolves to a servable file.
async fn find_index(root: &Path, dir: &Path, block_internal: bool) -> Option<(PathBuf, Metadata)> {
    for name in INDEX_FILES {
        if let Some(Located::File(file, meta)) = locate(root, &dir.join(name), block_internal).await
        {
            return Some((file, meta));
        }
    }
    None
}

/// 301 to the folder form of the client's own URL, query kept. The `Location` is the
/// relative reference `./<last segment>/`, copied still-encoded from the request: it
/// resolves against the URL the client actually used, so a site's mount prefix (and any
/// path the proxy saw) is kept without the server reconstructing it, and a `./` relative
/// path can't name another scheme or host — no open redirect.
fn redirect_to_folder(client: &Uri) -> Response<Full<Bytes>> {
    let last = client.path().rsplit('/').next().unwrap_or_default();
    let mut location = format!("./{last}/");
    if let Some(q) = client.query() {
        location.push('?');
        location.push_str(q);
    }
    let Ok(location) = HeaderValue::from_str(&location) else {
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
    if not_modified(conds, &etag, mtime) {
        return Ok(
            base_headers(StatusCode::NOT_MODIFIED, mime, &etag, &last_modified, cache)
                .body(Full::new(Bytes::new()))
                .unwrap(),
        );
    }

    // Range → 206 (read only the requested slice) / 416.
    if let Some(spec) = &conds.range {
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

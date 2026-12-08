//! Response policy for a resolved static file, decided from its name and the request's
//! conditional/range headers alone (no I/O): Range parsing, conditional GET, the
//! freshness policy, the SPA-fallback asset test, and the Content-Type table.

use super::ReqConds;
use std::path::Path;
use std::time::UNIX_EPOCH;

pub(super) enum RangeOutcome {
    Full,
    Partial { start: u64, end: u64 },
    Unsatisfiable,
}

/// Parse a single `Range: bytes=…` (see the object store's copy for the RFC 9110
/// semantics): malformed / unknown-unit / multi-range → serve the full 200; a
/// well-formed out-of-bounds range → 416.
pub(super) fn parse_range(spec: &str, total: u64) -> RangeOutcome {
    let Some(rest) = spec.trim().strip_prefix("bytes=") else {
        return RangeOutcome::Full;
    };
    if rest.contains(',') {
        return RangeOutcome::Full;
    }
    let Some((a, b)) = rest.split_once('-') else {
        return RangeOutcome::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    let (start, end) = match (a.is_empty(), b.is_empty()) {
        (true, false) => match b.parse::<u64>() {
            Ok(0) => return RangeOutcome::Unsatisfiable,
            Ok(_) if total == 0 => return RangeOutcome::Unsatisfiable,
            Ok(n) => (total - n.min(total), total - 1),
            Err(_) => return RangeOutcome::Full,
        },
        (false, true) => match a.parse::<u64>() {
            Ok(start) if start < total => (start, total - 1),
            Ok(_) => return RangeOutcome::Unsatisfiable,
            Err(_) => return RangeOutcome::Full,
        },
        (false, false) => match (a.parse::<u64>(), b.parse::<u64>()) {
            (Ok(start), Ok(end)) => {
                if start > end || start >= total {
                    return RangeOutcome::Unsatisfiable;
                }
                (start, end.min(total - 1))
            }
            _ => return RangeOutcome::Full,
        },
        (true, true) => return RangeOutcome::Full,
    };
    RangeOutcome::Partial { start, end }
}

/// RFC 9110 conditional GET: If-None-Match (weak compare) takes precedence over
/// If-Modified-Since. `true` ⇒ respond 304.
pub(super) fn not_modified(conds: &ReqConds, etag: &str, mtime: u64) -> bool {
    if let Some(inm) = &conds.if_none_match {
        let ours = etag.trim_matches('"');
        return inm.split(',').any(|t| {
            let t = t.trim();
            t == "*" || t.strip_prefix("W/").unwrap_or(t).trim_matches('"') == ours
        });
    }
    if let Some(ims) = &conds.if_modified_since
        && let Ok(t) = httpdate::parse_http_date(ims)
        && let Ok(since) = t.duration_since(UNIX_EPOCH)
    {
        return mtime <= since.as_secs();
    }
    false
}

/// The lowercased final extension of `path`, if it has one. Legacy sites (and anything
/// authored on Windows/macOS) carry `.JPG`/`.HTM`/`.GIF`; extension tables match on this.
fn extension_lower(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
}

/// Freshness policy for a resolved file, keyed off its name (no config, no I/O):
/// - an HTML document (`is_html`) → `no-cache` (must revalidate every load so a redeploy
///   is picked up; the ETag machinery makes that a cheap 304). Also covers the
///   SPA-fallback index.html and a folder's index file, which resolve here.
/// - a build-fingerprinted asset (`is_fingerprinted`) → `immutable`, cached ~forever:
///   the content hash IS the version, so the byte stream never changes under that name.
///   This is THE fix for the "11 MB wasm re-downloaded every load" report.
/// - anything else → a short `max-age`; still revalidates via ETag/Last-Modified once
///   stale, so an overwrite is picked up within the window.
pub(super) fn cache_control(path: &Path) -> &'static str {
    if is_html(path) {
        "no-cache"
    } else if is_fingerprinted(path) {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    }
}

/// `.html`/`.htm`, and the server-side-include spellings `.shtml`/`.shtm` that legacy
/// sites use for ordinary pages (served as-is: no SSI processing).
fn is_html(path: &Path) -> bool {
    matches!(
        extension_lower(path).as_deref(),
        Some("html" | "htm" | "shtml" | "shtm")
    )
}

/// Heuristic: does this file name carry a build content-hash segment? Splits the stem
/// (name minus final extension) on `-`, `.`, `_` and matches any 8–64 char ASCII-hex
/// run. Covers trunk (`app-8f3a2b1c_bg.wasm`, `app-<hex>.js/.css`; splitting `_` peels
/// wasm-bindgen's `_bg`), Vite (`index.4e2f8a91.js`), and webpack `[contenthash:8+]`.
/// A hand-named `index.html` / `logo.png` / `main.js` has no such segment.
pub(super) fn is_fingerprinted(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    stem.split(['-', '.', '_'])
        .any(|seg| (8..=64).contains(&seg.len()) && seg.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Does the request path name a build asset (a known non-HTML content extension)?
/// Used to suppress the SPA index.html fallback for a missing asset — serving HTML as
/// `application/wasm`/`javascript` breaks the client. HTML/dotless/unknown extensions
/// stay eligible for the fallback (real client-side routes).
pub(super) fn has_asset_extension(path: &Path) -> bool {
    matches!(
        extension_lower(path).as_deref(),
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

/// Content-Type by (case-insensitive) extension; unknown → `application/octet-stream`.
pub(super) fn guess_mime(path: &Path) -> &'static str {
    if is_html(path) {
        return "text/html; charset=utf-8";
    }
    match extension_lower(path).as_deref() {
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("bmp") => "image/bmp",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("txt") => "text/plain; charset=utf-8",
        Some("csv") => "text/csv; charset=utf-8",
        Some("xml") => "application/xml",
        Some("wasm") => "application/wasm",
        Some("pdf") => "application/pdf",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("mid" | "midi") => "audio/midi",
        Some("ogg" | "oga") => "audio/ogg",
        Some("m4a") => "audio/mp4",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("swf") => "application/x-shockwave-flash",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_covers_legacy_types_case_insensitively() {
        for (name, want) in [
            ("page.shtml", "text/html; charset=utf-8"),
            ("page.SHTML", "text/html; charset=utf-8"),
            ("page.shtm", "text/html; charset=utf-8"),
            ("INDEX.HTM", "text/html; charset=utf-8"),
            ("photo.JPG", "image/jpeg"),
            ("clip.mov", "video/quicktime"),
            ("song.mp3", "audio/mpeg"),
            ("intro.swf", "application/x-shockwave-flash"),
            ("ding.wav", "audio/wav"),
            ("tune.mid", "audio/midi"),
            ("tune.midi", "audio/midi"),
            ("favicon.ico", "image/x-icon"),
            ("feed.xml", "application/xml"),
            ("no-extension", "application/octet-stream"),
            ("archive.unknownext", "application/octet-stream"),
        ] {
            assert_eq!(guess_mime(Path::new(name)), want, "{name}");
        }
    }

    #[test]
    fn shtml_and_uppercase_html_revalidate() {
        for name in ["page.shtml", "INDEX.HTML", "a.HTM"] {
            assert_eq!(cache_control(Path::new(name)), "no-cache", "{name}");
        }
        assert!(has_asset_extension(Path::new("APP.JS")));
        assert!(!has_asset_extension(Path::new("page.shtml")));
    }

    #[test]
    fn fingerprint_detection() {
        for name in [
            "pw-studio-web-8f3a2b1c_bg.wasm",
            "app-8f3a2b1c.js",
            "index.4e2f8a91.js",
            "style.0a1b2c3d4e5f6789.css",
        ] {
            assert!(is_fingerprinted(Path::new(name)), "{name} should be hashed");
        }
        for name in [
            "index.html",
            "main.js",
            "logo.png",
            "robots.txt",
            "app-1234.js",
        ] {
            assert!(
                !is_fingerprinted(Path::new(name)),
                "{name} should NOT be hashed"
            );
        }
    }
}

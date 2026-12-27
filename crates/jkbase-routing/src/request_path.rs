//! Request path → filesystem path, for an UNTRUSTED client.
//!
//! The raw URI path is percent-decoded segment by segment and each decoded segment must
//! be a single plain file name: an encoded `/` (`%2F`) or NUL (`%00`) is refused, never
//! turned into a separator or a C-string terminator, and a `.`/`..` segment (raw or
//! `%2E`-encoded) is refused rather than resolved. The result is pushed onto the root one
//! component at a time, so the joined path cannot climb above the root by construction;
//! the caller's own resolution (the agent's canonicalize + `starts_with`, the proxy's
//! `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`) still guards against symlinks.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

/// Why a request path was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    /// Not a well-formed path: a bad `%` escape, or an escape that decodes to `/` or NUL
    /// inside a segment. → 400.
    Malformed,
    /// Well-formed but names a `.`/`..` segment. Refused like a missing file. → 404.
    DotSegment,
}

/// A decoded request path: its segments, each a single non-empty file name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SitePath {
    segments: Vec<OsString>,
}

impl SitePath {
    /// Decode `raw` (the URI path below the site's mount, leading `/` optional). Empty
    /// segments (`a//b`, the leading `/`) are skipped, as a filesystem would.
    pub fn parse(raw: &str) -> Result<Self, PathError> {
        let mut segments = Vec::new();
        for raw_seg in raw.split('/').filter(|s| !s.is_empty()) {
            let seg = percent_decode(raw_seg)?;
            if seg.contains(&b'/') || seg.contains(&0) {
                return Err(PathError::Malformed);
            }
            if seg == b"." || seg == b".." {
                return Err(PathError::DotSegment);
            }
            segments.push(OsString::from_vec(seg));
        }
        Ok(Self { segments })
    }

    /// The final decoded segment (the file or folder name), if any.
    pub fn last(&self) -> Option<&OsStr> {
        self.segments.last().map(OsString::as_os_str)
    }

    /// The decoded segments, in order. Each is one non-empty file name: never `.`/`..`,
    /// never containing `/` or NUL.
    pub fn segments(&self) -> impl Iterator<Item = &OsStr> {
        self.segments.iter().map(OsString::as_os_str)
    }

    /// This path with one more segment, `name`, which must itself be a plain file name
    /// (the walk only appends the fixed [`crate::INDEX_FILES`]).
    pub(crate) fn join(&self, name: &str) -> Self {
        debug_assert!(!name.is_empty() && !name.contains('/') && name != "." && name != "..");
        let mut segments = self.segments.clone();
        segments.push(OsString::from(name));
        Self { segments }
    }

    /// The empty path: the root itself.
    pub(crate) fn root() -> Self {
        Self {
            segments: Vec::new(),
        }
    }

    /// `root` with each segment pushed as one normal component.
    pub fn under(&self, root: &Path) -> PathBuf {
        let mut p = root.to_path_buf();
        for seg in &self.segments {
            p.push(seg);
        }
        p
    }
}

/// Strict RFC 3986 percent-decoding to raw bytes: `%` must be followed by two hex digits.
/// `+` is NOT a space in a path. Bytes need not be UTF-8 (Linux file names are bytes).
pub(crate) fn percent_decode(s: &str) -> Result<Vec<u8>, PathError> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
            match (hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
                (Some(hi), Some(lo)) => out.push((hi * 16 + lo) as u8),
                _ => return Err(PathError::Malformed),
            }
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segs(raw: &str) -> Vec<Vec<u8>> {
        SitePath::parse(raw)
            .unwrap()
            .segments
            .into_iter()
            .map(OsString::into_vec)
            .collect()
    }

    #[test]
    fn decodes_escapes_per_segment() {
        assert_eq!(
            segs("/My%20Photos/a%2Bb+c.jpg"),
            [&b"My Photos"[..], b"a+b+c.jpg"]
        );
        assert_eq!(segs("/caf%C3%A9/x"), ["café".as_bytes(), b"x"]);
        // Lowercase hex, non-UTF-8 bytes (a Latin-1 file name) are data.
        assert_eq!(segs("/a%e9"), [&b"a\xe9"[..]]);
        // `%25` is a literal `%`, decoded exactly once.
        assert_eq!(segs("/100%2541"), [&b"100%41"[..]]);
        // Empty segments collapse; root and the empty path have no segments.
        assert_eq!(segs("//a///b/"), [&b"a"[..], b"b"]);
        assert!(segs("/").is_empty());
        assert!(segs("").is_empty());
    }

    #[test]
    fn rejects_bad_escapes() {
        for raw in ["/%", "/%2", "/a%zz", "/%G0", "/%%41", "/a%2", "/%-1"] {
            assert_eq!(
                SitePath::parse(raw).unwrap_err(),
                PathError::Malformed,
                "{raw}"
            );
        }
    }

    #[test]
    fn encoded_separator_and_nul_are_refused() {
        for raw in [
            "/a%2Fb",
            "/a%2fb",
            "/%2F",
            "/..%2Fetc%2Fpasswd",
            "/%2e%2e%2f_servers",
            "/index.html%00.png",
            "/%00",
        ] {
            assert_eq!(
                SitePath::parse(raw).unwrap_err(),
                PathError::Malformed,
                "{raw}"
            );
        }
    }

    #[test]
    fn dot_segments_are_refused_raw_or_encoded() {
        for raw in [
            "/..",
            "/../etc/passwd",
            "/a/../../b",
            "/./a",
            "/a/.",
            "/%2e%2e/etc",
            "/%2E%2E",
            "/.%2e/x",
            "/%2e",
        ] {
            assert_eq!(
                SitePath::parse(raw).unwrap_err(),
                PathError::DotSegment,
                "{raw}"
            );
        }
        // Dots that aren't a whole segment are ordinary names.
        assert_eq!(segs("/...").len(), 1);
        assert_eq!(segs("/..a/.b").len(), 2);
    }

    #[test]
    fn joined_path_stays_under_root() {
        let root = Path::new("/srv/site");
        for raw in ["/a/b c", "//x", "/%5Cetc", "/a%5C..%5C..", "/~root", "/C:"] {
            let p = SitePath::parse(raw).unwrap().under(root);
            assert!(p.starts_with(root), "{raw} → {p:?}");
            assert!(
                p.components()
                    .skip(root.components().count())
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
                "{raw} → {p:?}"
            );
        }
    }
}

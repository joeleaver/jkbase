//! The platform's reserved `/_jkbase/` namespace is never a public address on a tenant host.
//!
//! The in-VM agent serves the host's control endpoints (`/_jkbase/health`, `/logs`, `/sync`,
//! `/resync-clock`, `/db*`) on the same `:80` the proxy forwards tenant traffic to. The host's own
//! callers (log shipper, watchdog probe, sync/clock, DB ops/gateway/ingress, inbound mail) connect
//! to the VM directly and never pass through here, so the edge has no reason to forward ANY
//! `/_jkbase` request: it answers 404 before resolving the host, stamping activity or waking a
//! hibernated VM. A tenant app's own `/_jkbase/...` route (`[mail.inbound] route`) is likewise
//! reached only host→VM.
//!
//! The test is deliberately broader than the agent's exact-match dispatch, so no path form the
//! agent — or anything else behind the edge — might treat as the namespace slips through: the
//! path is percent-decoded to a fixpoint, `\` is read as `/`, dot segments are resolved, empty
//! segments dropped, and the first segment is compared case-insensitively with any `;params`
//! and stray whitespace/control bytes cut off. Over-refusing a tenant's own `/_JKBASE;x` page
//! costs nothing; under-refusing one form reopens every endpoint behind it.

/// The path segment naming the agent's host-only control namespace.
const AGENT_CONTROL_SEGMENT: &str = "_jkbase";

/// Percent-decoding passes before giving up: each pass strips one layer of `%25` nesting, and a
/// path still changing after this many is refused outright (no legitimate URL nests this deep).
const MAX_DECODE_PASSES: usize = 8;

/// Whether `path` (a request target's path, as the client sent it) addresses the platform's
/// reserved control namespace and must be refused at the edge.
pub(crate) fn is_platform_control_path(path: &str) -> bool {
    let mut cur: Vec<u8> = path.as_bytes().to_vec();
    let mut settled = false;
    for _ in 0..MAX_DECODE_PASSES {
        let next = percent_decode(&cur);
        if next == cur {
            settled = true;
            break;
        }
        cur = next;
    }
    if !settled {
        return true;
    }
    first_segment(&cur).is_some_and(|seg| {
        let seg = seg.split(|&b| b == b';').next().unwrap_or_default();
        let seg = trim_noise(seg);
        seg.eq_ignore_ascii_case(AGENT_CONTROL_SEGMENT.as_bytes())
    })
}

/// One pass of `%XX` decoding; a malformed escape is kept as-is.
fn percent_decode(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'%'
            && let (Some(h), Some(l)) = (
                src.get(i + 1).and_then(|b| hex(*b)),
                src.get(i + 2).and_then(|b| hex(*b)),
            )
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(src[i]);
        i += 1;
    }
    out
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The first segment that survives dot-segment resolution (`/a/../_jkbase` → `_jkbase`,
/// `/../_jkbase` → `_jkbase`), treating `\` as a separator and skipping empty segments.
fn first_segment(path: &[u8]) -> Option<&[u8]> {
    let mut stack: Vec<&[u8]> = Vec::new();
    for seg in path.split(|&b| b == b'/' || b == b'\\') {
        match trim_noise(seg) {
            b"" | b"." => {}
            b".." => {
                stack.pop();
            }
            _ => stack.push(seg),
        }
    }
    stack.first().copied()
}

/// Cut ASCII whitespace and control bytes (NUL, tab, …) from both ends.
fn trim_noise(mut s: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = s
        && (first.is_ascii_whitespace() || first.is_ascii_control())
    {
        s = rest;
    }
    while let [rest @ .., last] = s
        && (last.is_ascii_whitespace() || last.is_ascii_control())
    {
        s = rest;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::is_platform_control_path as refused;

    #[test]
    fn every_agent_control_endpoint_is_refused() {
        for p in [
            "/_jkbase/health",
            "/_jkbase/logs",
            "/_jkbase/sync",
            "/_jkbase/resync-clock",
            "/_jkbase/db",
            "/_jkbase/db/backup",
            "/_jkbase/db/restore",
            "/_jkbase/db/query",
            "/_jkbase/db/schema",
            "/_jkbase/db/status",
            "/_jkbase/db/rewrite-covers",
            "/_jkbase/mail",
            "/_jkbase/",
            "/_jkbase",
            "/_jkbase/not-yet-an-endpoint",
        ] {
            assert!(refused(p), "{p} must be refused");
        }
    }

    #[test]
    fn odd_and_encoded_forms_are_refused() {
        for p in [
            "//_jkbase/logs",
            "///_jkbase//logs",
            "/./_jkbase/logs",
            "/x/../_jkbase/logs",
            "/../_jkbase/logs",
            "/%2e%2e/_jkbase/logs",
            "/%5fjkbase/logs",
            "/%5Fjkbase/logs",
            "/_jkbase%2flogs",
            "/_jkbase%2Flogs",
            "/%2f_jkbase/logs",
            "/%255fjkbase/logs",
            "/%25255fjkbase/logs",
            "/_JKBASE/logs",
            "/_JkBase/LOGS",
            "/_jkbase;x=1/logs",
            "/_jkbase%00/logs",
            "/_jkbase%20/logs",
            "/%09_jkbase/logs",
            "\\_jkbase\\logs",
            "/\\_jkbase/logs",
            "/%5c_jkbase/logs",
        ] {
            assert!(refused(p), "{p} must be refused");
        }
    }

    #[test]
    fn decoding_that_never_settles_is_refused() {
        let mut p = "_".to_string();
        for _ in 0..12 {
            p = p.replace('%', "%25").replace('_', "%5f");
        }
        assert!(refused(&format!("/{p}jkbase/logs")));
    }

    #[test]
    fn tenant_paths_pass() {
        for p in [
            "/",
            "/index.html",
            "/api/_jkbase/logs",
            "/_jkbasex/logs",
            "/jkbase/logs",
            "/x_jkbase/logs",
            "/_jkbas",
            "/static/%5fjkbase",
            "/a/b/../c",
            "*",
            "",
            "/%zz/_jkbase",
            "/100%",
        ] {
            assert!(!refused(p), "{p} must pass");
        }
    }
}

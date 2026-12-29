//! `/<bucket>/<key>`, parsed once. The key it gives is the one the access map judges and the one
//! the store looks up, byte for byte, so no spelling of a path can be judged as one key and read as
//! another. Nothing is normalised: a path that would need it is refused, the same rules a signed
//! link will have.

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Ambiguous;

/// The bucket and key of a raw request path; `None` if it names no key. Refused: a `.` or `..`
/// segment (written or encoded), an empty segment, an encoded `/`, `\` or `%`, a `\`, a control
/// character, an escape that isn't one, and what isn't UTF-8.
pub(super) fn parse(raw: &str) -> Result<Option<(String, String)>, Ambiguous> {
    let raw = raw.strip_prefix('/').ok_or(Ambiguous)?;
    let mut segments = Vec::new();
    let mut rest = raw.split('/').peekable();
    while let Some(segment) = rest.next() {
        // Only the last may be empty: a key may end in `/`.
        if segment.is_empty() && (rest.peek().is_some() || segments.is_empty() && !raw.is_empty()) {
            return Err(Ambiguous);
        }
        segments.push(decode(segment)?);
    }
    let bucket = segments.remove(0);
    let key = segments.join("/");
    Ok((!bucket.is_empty() && !key.is_empty()).then_some((bucket, key)))
}

fn decode(segment: &str) -> Result<String, Ambiguous> {
    let mut out = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(b) = bytes.next() {
        let b = match b {
            b'%' => {
                let mut digit = || {
                    let d = bytes.next().map(char::from)?.to_digit(16)?;
                    u8::try_from(d).ok()
                };
                let (Some(high), Some(low)) = (digit(), digit()) else {
                    return Err(Ambiguous);
                };
                match high << 4 | low {
                    b'/' | b'%' => return Err(Ambiguous),
                    b => b,
                }
            }
            b => b,
        };
        if b == b'\\' || b.is_ascii_control() {
            return Err(Ambiguous);
        }
        out.push(b);
    }
    match String::from_utf8(out) {
        Ok(s) if s != "." && s != ".." => Ok(s),
        _ => Err(Ambiguous),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_path_one_key() {
        for (raw, bucket, key) in [
            ("/b/k", "b", "k"),
            ("/b/a/b.c/k", "b", "a/b.c/k"),
            ("/b/a%20b+c", "b", "a b+c"),
            ("/b/%C3%A9%2e%2E%2e", "b", "é..."),
            ("/b/.well-known", "b", ".well-known"),
            ("/b/dir/", "b", "dir/"),
        ] {
            let want = Some((bucket.to_string(), key.to_string()));
            assert_eq!(parse(raw), Ok(want), "{raw}");
        }
        for none in ["/", "/b", "/b/"] {
            assert_eq!(parse(none), Ok(None), "{none}");
        }
    }

    #[test]
    fn a_path_that_could_be_read_two_ways_is_refused() {
        for raw in [
            "",
            "*",
            "b/k",
            "//",
            "//k",
            "//b/k",
            "/b//k",
            "/b/k//",
            "/b//",
            "/b/./k",
            "/b/../k",
            "/b/k/..",
            "/b/k/.",
            "/../b/k",
            "/b/%2e%2e/k",
            "/b/.%2E/k",
            "/b/%2e",
            "/b%2Fk",
            "/b/pub%2f..%2fkey",
            "/b/a%5Cb",
            "/b/a\\b",
            "/b/a%25b",
            "/b/a%252Fb",
            "/b/a%00",
            "/b/a%0a",
            "/b/a%7f",
            "/b/a%",
            "/b/a%2",
            "/b/a%zz",
            "/b/a%+1",
            "/b/%ff",
            "/b/%C0%AF",
        ] {
            assert_eq!(parse(raw), Err(Ambiguous), "{raw}");
        }
    }
}

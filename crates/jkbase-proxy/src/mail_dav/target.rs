//! Which addresses lead to the VM's calendars and contacts. Everything else that its HTTP port
//! serves (management, JMAP, sign-in pages, metrics, files) is refused here (P0-MBX-5).
//!
//! The test is on the raw text, and whatever two programs could read differently is refused, not
//! put right: dot segments, empty segments, backslashes, and an encoded dot, slash, backslash,
//! percent or control character. So nothing has to be decoded twice, and what passes means the
//! same to the VM as it did here.

/// What a path asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    /// The VM's to answer.
    Dav,
    /// Where a client that knows only the host name starts (RFC 6764 §5). The host answers.
    WellKnown(&'static str),
}

pub(super) fn target(path: &str) -> Option<Target> {
    match path {
        "/.well-known/caldav" => Some(Target::WellKnown("/dav/cal")),
        "/.well-known/carddav" => Some(Target::WellKnown("/dav/card")),
        _ => is_dav(path).then_some(Target::Dav),
    }
}

fn is_dav(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    let mut segments = rest.split('/').peekable();
    let collection = segments.next() == Some("dav")
        && matches!(segments.next(), Some("cal" | "card" | "pal" | "itip"));
    if !collection || !plain(path) {
        return false;
    }
    while let Some(segment) = segments.next() {
        // Empty only behind a trailing slash.
        let last = segments.peek().is_none();
        if matches!(segment, "." | "..") || (segment.is_empty() && !last) {
            return false;
        }
    }
    true
}

/// Visible ASCII without `\`, `?` and `#`, and no escape that hides something.
fn plain(path: &str) -> bool {
    let mut bytes = path.bytes();
    while let Some(b) = bytes.next() {
        match b {
            b'%' => {
                let mut digit = || bytes.next().and_then(|b| char::from(b).to_digit(16));
                let (Some(high), Some(low)) = (digit(), digit()) else {
                    return false;
                };
                match (high * 16 + low) as u8 {
                    0..=0x1f | 0x7f | b'.' | b'/' | b'\\' | b'%' => return false,
                    _ => {}
                }
            }
            b'\\' | b'?' | b'#' => return false,
            0x21..=0x7e => {}
            _ => return false,
        }
    }
    true
}

/// The path of an address in a header (`Destination`, `Location`), if it is a calendar's or a
/// contact's on `host` itself: a path, or a whole `https` address.
pub(super) fn own_path<'a>(address: &'a str, host: &str) -> Option<&'a str> {
    const SCHEME: &str = "https://";
    let path = match address.get(..SCHEME.len()) {
        Some(scheme) if scheme.eq_ignore_ascii_case(SCHEME) => {
            let rest = &address[SCHEME.len()..];
            let (authority, path) = rest.split_at(rest.find('/')?);
            let name = authority.strip_suffix(":443").unwrap_or(authority);
            if !name.eq_ignore_ascii_case(host) {
                return None;
            }
            path
        }
        _ => address,
    };
    is_dav(path).then_some(path)
}

/// Whether every resource an `If` header names (RFC 4918 §10.4.2) is one of ours. The VM looks
/// each of them up.
pub(super) fn if_header_stays(value: &str, host: &str) -> bool {
    let mut rest = value.trim_start();
    while let Some(first) = rest.chars().next() {
        let after = match first {
            '<' => {
                let Some((address, after)) = rest[1..].split_once('>') else {
                    return false;
                };
                if own_path(address, host).is_none() {
                    return false;
                }
                after
            }
            '(' => match end_of_list(&rest[1..]) {
                Some(after) => after,
                None => return false,
            },
            _ => return false,
        };
        rest = after.trim_start();
    }
    true
}

/// What follows the list whose inside `rest` begins with. A `)` in a token or tag doesn't end it.
fn end_of_list(mut rest: &str) -> Option<&str> {
    loop {
        let at = rest.find([')', '<', '['])?;
        let (found, after) = (rest.as_bytes()[at], &rest[at + 1..]);
        rest = match found {
            b')' => return Some(after),
            b'<' => after.split_once('>')?.1,
            _ => after.split_once(']')?.1,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "mbx-0a.mail.example.test";

    #[test]
    fn calendars_and_contacts_pass() {
        for path in [
            "/dav/cal",
            "/dav/cal/",
            "/dav/card/jo%40shop.example/default/a%20b.vcf",
            "/dav/pal/jo%40shop.example/",
            "/dav/itip/jo%40shop.example/inbox/",
            "/dav/cal/jo@shop.example/default/x..y.ics",
            "/dav/cal/a/dav/file/b",
        ] {
            assert_eq!(target(path), Some(Target::Dav), "{path}");
        }
        for (path, to) in [
            ("/.well-known/caldav", "/dav/cal"),
            ("/.well-known/carddav", "/dav/card"),
        ] {
            assert_eq!(target(path), Some(Target::WellKnown(to)));
            assert_eq!(target(to), Some(Target::Dav));
        }
    }

    #[test]
    fn nothing_else_does() {
        for path in [
            "",
            "*",
            "/",
            "/dav",
            "/dav/",
            "/dav/file/",
            "/dav/calx",
            "/dav/cal;x/",
            "/DAV/cal",
            "/d%61v/cal",
            "/dav/c%61l/",
            "/jmap",
            "/jmap/",
            "/admin",
            "/api/schema",
            "/auth/token",
            "/account",
            "/metrics/prometheus",
            "/healthz/ready",
            "/login",
            "/.well-known/",
            "/.well-known/caldav/",
            "/.well-known/caldav/../jmap",
            "/.well-known/jmap",
            "/.well-known/openid-configuration",
            "//dav/cal/",
            "/dav//cal/",
            "/dav/cal//",
            "/dav/cal//jmap",
            "/x/dav/cal/",
            "/dav/../jmap/",
            "/dav/cal/..",
            "/dav/cal/../../jmap/",
            "/dav/cal/./x",
            "/dav/cal/.",
            "/dav/cal/%2e%2e/%2E%2E/jmap/",
            "/dav/cal/.%2e/x",
            "/dav/cal/%252e%252e/x",
            "/dav/cal/..%2f..%2fjmap",
            "/dav/cal/..%5c..%5Cjmap",
            "/dav/cal\\..\\jmap",
            "/dav/cal/a%00b",
            "/dav/cal/a%0d%0ab",
            "/dav/cal/a%7f",
            "/dav/cal/a%",
            "/dav/cal/a%4",
            "/dav/cal/a%zz",
            "/dav/cal/a%+1",
            "/dav/cal/ä",
            "/dav/cal/a b",
            "/dav/cal/a?b",
            "/dav/cal/a#b",
        ] {
            assert_eq!(target(path), None, "{path}");
        }
    }

    #[test]
    fn an_address_in_a_header_is_the_hosts_own() {
        let path = "/dav/cal/jo/default/x.ics";
        for address in [
            path.to_string(),
            format!("https://{HOST}{path}"),
            format!("HTTPS://{}:443{path}", HOST.to_uppercase()),
        ] {
            assert_eq!(own_path(&address, HOST), Some(path), "{address}");
        }
        for address in [
            String::new(),
            "dav/cal/x".into(),
            format!("//{HOST}{path}"),
            format!("http://{HOST}{path}"),
            format!("https://{HOST}"),
            format!("https://{HOST}:8080{path}"),
            format!("https://{HOST}.evil.test{path}"),
            format!("https://jo@{HOST}{path}"),
            format!("https://mbx-0b.mail.example.test{path}"),
            format!("https://{HOST}/dav/file/x"),
            format!("https://{HOST}/jmap/{path}"),
            format!("https://{HOST}/dav/cal/../file/x"),
            format!("https://{HOST}/dav/cal/%2e%2e/file/x"),
            format!("{path}?a"),
            format!(" {path}"),
            "/dav/file/x".into(),
            "/.well-known/caldav".into(),
            "https:/ä".into(),
        ] {
            assert_eq!(own_path(&address, HOST), None, "{address}");
        }
    }

    #[test]
    fn an_if_header_names_our_resources_only() {
        for ok in [
            "",
            "(<urn:stalwart:lock:1>)",
            "(Not <urn:a)b> [\"x)y\"]) ([W/\"z\"])",
            "</dav/cal/jo/> (<urn:a>) <https://mbx-0a.mail.example.test/dav/card/jo/> ([\"e\"])",
        ] {
            assert!(if_header_stays(ok, HOST), "{ok}");
        }
        for bad in [
            "</dav/file/jo/x> ([\"e\"])",
            "(<urn:a>) </jmap/> (<urn:b>)",
            "<https://other.example/dav/cal/> (<urn:a>)",
            "</dav/cal/jo/",
            "(<urn:a>",
            "(<urn:a)",
            "urn:a",
            "(<urn:a>) x </dav/file/> ()",
        ] {
            assert!(!if_header_stays(bad, HOST), "{bad}");
        }
    }
}

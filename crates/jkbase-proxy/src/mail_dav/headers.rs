//! The headers that cross, both ways by name: what isn't listed doesn't pass. So nothing that says
//! who the client is, or frames a message, comes from the wire, and no answer sets a cookie, a
//! policy or another place to go.

use super::target::{if_header_stays, own_path};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, StatusCode};

/// The challenge is the host's own, with or without the VM.
pub(super) const CHALLENGE: HeaderValue =
    HeaderValue::from_static("Basic realm=\"Calendars and contacts\", charset=\"UTF-8\"");

const TO_VM: [&str; 21] = [
    "accept",
    "accept-charset",
    "accept-encoding",
    "accept-language",
    "authorization",
    "brief",
    "caldav-timezones",
    "content-encoding",
    "content-language",
    "content-type",
    "depth",
    "if-match",
    "if-modified-since",
    "if-none-match",
    "if-schedule-tag-match",
    "if-unmodified-since",
    "lock-token",
    "overwrite",
    "prefer",
    "schedule-reply",
    "timeout",
];

/// `link` offers the mail server's source (AGPL §13).
const TO_CLIENT: [&str; 16] = [
    "accept-patch",
    "allow",
    "cache-control",
    "content-encoding",
    "content-language",
    "content-type",
    "date",
    "dav",
    "etag",
    "last-modified",
    "link",
    "lock-token",
    "preference-applied",
    "retry-after",
    "schedule-tag",
    "vary",
];

/// What the VM is sent. `Err`: the request names something that isn't its host's calendars or
/// contacts, or is ambiguous.
pub(super) fn to_vm(src: &HeaderMap, host: &str) -> Result<HeaderMap, StatusCode> {
    let mut out = HeaderMap::with_capacity(16);
    for name in TO_VM {
        for value in src.get_all(name) {
            out.append(HeaderName::from_static(name), value.clone());
        }
    }
    // The VM takes the last of several, whatever we looked at.
    let mut destinations = src.get_all("destination").iter();
    if let Some(to) = destinations.next() {
        if destinations.next().is_some() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let path = to.to_str().ok().and_then(|to| own_path(to, host));
        let path = path.ok_or(StatusCode::FORBIDDEN)?;
        let path = HeaderValue::from_str(path).map_err(|_| StatusCode::BAD_REQUEST)?;
        out.insert("destination", path);
    }
    for value in src.get_all("if") {
        let stays = value.to_str().is_ok_and(|v| if_header_stays(v, host));
        if !stays {
            return Err(StatusCode::FORBIDDEN);
        }
        out.append("if", value.clone());
    }
    let host = HeaderValue::from_str(host).map_err(|_| StatusCode::BAD_REQUEST)?;
    out.insert(header::HOST, host);
    // One connection for one request: the next may be somebody else's.
    out.insert(header::CONNECTION, HeaderValue::from_static("close"));
    if let Some(agent) = src.get(header::USER_AGENT) {
        out.insert(header::USER_AGENT, agent.clone());
    }
    Ok(out)
}

/// What the client gets of the VM's answer. `Err`: it leads elsewhere.
pub(super) fn to_client(
    status: StatusCode,
    src: &HeaderMap,
    method: &Method,
    host: &str,
) -> Result<HeaderMap, &'static str> {
    if status.is_informational() {
        return Err("the VM wants another protocol");
    }
    let mut out = HeaderMap::with_capacity(16);
    for name in TO_CLIENT {
        for value in src.get_all(name) {
            out.append(HeaderName::from_static(name), value.clone());
        }
    }
    if let Some(to) = src.get(header::LOCATION) {
        match to.to_str().ok().and_then(|to| own_path(to, host)) {
            // As a path, it is the client's own host whatever the VM thinks that is.
            Some(path) => {
                let path = HeaderValue::from_str(path).map_err(|_| "a bad Location")?;
                out.insert(header::LOCATION, path);
            }
            None if status.is_redirection() => return Err("the VM redirects elsewhere"),
            None => {}
        }
    }
    if status == StatusCode::UNAUTHORIZED {
        out.insert(header::WWW_AUTHENTICATE, CHALLENGE);
    }
    // Without a body to count, the length is what the client asked for.
    if method == Method::HEAD
        && let Some(length) = src.get(header::CONTENT_LENGTH)
    {
        out.insert(header::CONTENT_LENGTH, length.clone());
    }
    inert(&mut out);
    Ok(out)
}

/// A browser that is led here runs nothing: a script could set cookies for the platform's domain.
pub(super) fn inert(headers: &mut HeaderMap) {
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "mbx-0a.mail.example.test";

    fn map(headers: &[(&'static str, &str)]) -> HeaderMap {
        let mut out = HeaderMap::new();
        for (name, value) in headers {
            out.append(*name, HeaderValue::from_str(value).unwrap());
        }
        out
    }

    #[test]
    fn the_vm_gets_what_dav_needs_and_no_word_on_who_asks() {
        let sent = map(&[
            ("host", "other.example"),
            ("authorization", "Basic eA=="),
            ("depth", "1"),
            ("x-forwarded-for", "172.16.0.1"),
            ("x_forwarded_for", "172.16.0.1"),
            ("forwarded", "for=172.16.0.1"),
            ("x-real-ip", "172.16.0.1"),
            ("cookie", "a=b"),
            ("connection", "upgrade"),
            ("upgrade", "websocket"),
            ("transfer-encoding", "chunked"),
            ("content-length", "7"),
            ("x-http-method-override", "DELETE"),
            ("destination", "https://mbx-0a.mail.example.test/dav/cal/a"),
        ]);
        let got = to_vm(&sent, HOST).unwrap();
        let want = map(&[
            ("host", HOST),
            ("authorization", "Basic eA=="),
            ("depth", "1"),
            ("connection", "close"),
            ("destination", "/dav/cal/a"),
        ]);
        assert_eq!(got, want);
    }

    #[test]
    fn a_request_that_names_another_place_is_refused() {
        let status = |headers: &[_]| to_vm(&map(headers), HOST).unwrap_err();
        for to in ["/dav/file/a", "/jmap/", "https://other.example/dav/cal/a"] {
            assert_eq!(status(&[("destination", to)]), StatusCode::FORBIDDEN);
        }
        let two = [("destination", "/dav/cal/a"), ("destination", "/dav/cal/b")];
        assert_eq!(status(&two), StatusCode::BAD_REQUEST);
        let named = [("if", "(<urn:a>)"), ("if", "</dav/file/> (<urn:a>)")];
        assert_eq!(status(&named), StatusCode::FORBIDDEN);
    }

    #[test]
    fn an_answer_sets_nothing_for_anyone_else() {
        let get = |status, headers: &[_]| to_client(status, &map(headers), &Method::GET, HOST);
        let got = get(
            StatusCode::OK,
            &[
                ("etag", "\"1\""),
                ("link", "<https://source.example/s>; rel=\"source\""),
                ("set-cookie", "a=b; Domain=example.test"),
                ("strict-transport-security", "max-age=1; includeSubDomains"),
                ("alt-svc", "h3=\"evil.example:443\""),
                ("clear-site-data", "\"*\""),
                ("access-control-allow-origin", "*"),
                ("content-security-policy", "default-src *"),
                ("refresh", "0; url=https://evil.example/"),
                ("location", "https://evil.example/"),
                ("content-length", "3"),
                ("x-anything", "1"),
            ],
        );
        let want = map(&[
            ("etag", "\"1\""),
            ("link", "<https://source.example/s>; rel=\"source\""),
            ("content-security-policy", "default-src 'none'; sandbox"),
            ("x-content-type-options", "nosniff"),
        ]);
        assert_eq!(got.unwrap(), want);
    }

    #[test]
    fn redirects_stay_and_the_challenge_is_ours() {
        let get = |status, name, value| {
            let answer = map(&[(name, value)]);
            to_client(status, &answer, &Method::GET, HOST)
        };
        let moved = StatusCode::TEMPORARY_REDIRECT;
        for to in ["/dav/cal", "https://mbx-0a.mail.example.test/dav/cal"] {
            assert_eq!(get(moved, "location", to).unwrap()["location"], "/dav/cal");
        }
        for to in ["https://evil.example/dav/cal", "//evil.example/", "/jmap/"] {
            assert!(get(moved, "location", to).is_err(), "{to}");
        }
        assert!(get(StatusCode::SWITCHING_PROTOCOLS, "upgrade", "x").is_err());
        let asked = get(
            StatusCode::UNAUTHORIZED,
            "www-authenticate",
            "Bearer realm=x",
        );
        assert_eq!(asked.unwrap()["www-authenticate"], CHALLENGE);
        let head = map(&[("content-length", "3")]);
        let head = to_client(StatusCode::OK, &head, &Method::HEAD, HOST).unwrap();
        assert_eq!(head["content-length"], "3");
    }
}

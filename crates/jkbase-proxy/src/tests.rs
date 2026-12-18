use super::*;
use crate::body::ActivityBody;
use crate::headers::{build_forward_headers, forwarded_node, is_client_identity_header};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame};
use std::task::{Context, Poll};

fn client(ip: &str) -> ClientInfo {
    ClientInfo {
        ip: ip.parse().unwrap(),
        proto: "https",
    }
}

fn headers(pairs: &[(&str, &str)]) -> hyper::HeaderMap {
    let mut h = hyper::HeaderMap::new();
    for (k, v) in pairs {
        h.append(
            hyper::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            hyper::header::HeaderValue::from_str(v).unwrap(),
        );
    }
    h
}

#[test]
fn client_identity_is_stamped_from_the_socket() {
    let out = build_forward_headers(&headers(&[("accept", "*/*")]), client("203.0.113.7"), false);
    assert_eq!(out["x-forwarded-for"], "203.0.113.7");
    assert_eq!(out["x-real-ip"], "203.0.113.7");
    assert_eq!(out["forwarded"], "for=203.0.113.7");
    assert_eq!(out["x-forwarded-proto"], "https");
    // Everything else still rides through.
    assert_eq!(out["accept"], "*/*");
}

#[test]
fn sibling_client_ip_headers_do_not_reach_the_backend() {
    // The near-universal "get the real IP" snippet is an ordered fallback:
    //   CF-Connecting-IP ?? True-Client-IP ?? X-Forwarded-For ?? REMOTE_ADDR
    // A tenant using it reads one of these BEFORE the header we stamp, so leaving them
    // attacker-controlled defeats the entire mechanism for that tenant.
    let src = headers(&[
        ("CF-Connecting-IP", "1.2.3.4"),
        ("True-Client-IP", "1.2.3.4"),
        ("X-Client-IP", "1.2.3.4"),
        ("X-Cluster-Client-IP", "1.2.3.4"),
        ("X-Original-Forwarded-For", "1.2.3.4"),
        ("X-Envoy-External-Address", "1.2.3.4"),
    ]);
    let out = build_forward_headers(&src, client("203.0.113.7"), false);
    for n in [
        "cf-connecting-ip",
        "true-client-ip",
        "x-client-ip",
        "x-cluster-client-ip",
        "x-original-forwarded-for",
        "x-envoy-external-address",
    ] {
        assert!(out.get(n).is_none(), "{n} reached the backend forgeable");
    }
    assert_eq!(out["x-forwarded-for"], "203.0.113.7");
}

#[test]
fn forwarded_host_family_cannot_be_forged_alongside_an_authoritative_proto() {
    // X-Forwarded-Proto is authoritative after this change. A framework in trusted-proxy mode
    // builds absolute URLs from host + scheme, so a forgeable X-Forwarded-Host turns a
    // password-reset mail into a token delivered to the attacker's domain.
    let src = headers(&[
        ("X-Forwarded-Host", "evil.example"),
        ("X-Forwarded-Port", "8443"),
        ("X-Forwarded-Server", "evil.example"),
        ("Via", "1.1 evil"),
    ]);
    let out = build_forward_headers(&src, client("203.0.113.7"), false);
    for n in [
        "x-forwarded-host",
        "x-forwarded-port",
        "x-forwarded-server",
        "via",
    ] {
        assert!(out.get(n).is_none(), "{n} reached the backend forgeable");
    }
    assert_eq!(out["x-forwarded-proto"], "https");
}

#[test]
fn connection_cannot_be_used_to_delete_the_stamped_identity() {
    // RFC 7230 §6.1: a recipient removes the headers `Connection` names. Forwarded verbatim it
    // is a client-controlled switch that deletes our stamping at any conforming backend.
    let src = headers(&[(
        "Connection",
        "keep-alive, x-real-ip, X_Forwarded_For, x-jkbase-site",
    )]);
    let out = build_forward_headers(&src, client("203.0.113.7"), false);
    let conn = out["connection"].to_str().unwrap();
    assert_eq!(
        conn, "keep-alive",
        "Connection still names a header we stamp: {conn}"
    );
    assert_eq!(out["x-forwarded-for"], "203.0.113.7");
    assert_eq!(out["x-real-ip"], "203.0.113.7");
}

#[test]
fn connection_upgrade_survives_for_websockets() {
    // The sanitizer must not break the WS handshake, which needs `Connection: upgrade`.
    let src = headers(&[("Connection", "Upgrade"), ("Upgrade", "websocket")]);
    let out = build_forward_headers(&src, client("203.0.113.7"), false);
    assert_eq!(out["connection"], "Upgrade");
    assert_eq!(out["upgrade"], "websocket");
}

#[test]
fn a_connection_naming_only_our_headers_is_dropped_entirely() {
    let src = headers(&[("Connection", "x-real-ip")]);
    let out = build_forward_headers(&src, client("203.0.113.7"), false);
    assert!(
        out.get("connection").is_none(),
        "empty Connection was forwarded"
    );
}

#[test]
fn site_header_underscore_variant_is_stripped() {
    // Same CGI-folding class as the identity headers; the proxy is equally sole authority.
    let src = headers(&[("X_JKbase_Site", "other")]);
    let out = build_forward_headers(&src, client("203.0.113.7"), false);
    assert!(out.get("x_jkbase_site").is_none());
    assert!(out.get("x-jkbase-site").is_none());
}

#[test]
fn underscore_variants_are_stripped_too() {
    // `X_Forwarded_For` is a different header name on the wire, so a tenant reading
    // `X-Forwarded-For` would never see it — but CGI-style environments (WSGI, CGI, nginx with
    // `underscores_in_headers on`) fold `-` to `_`, so both collapse to one
    // `HTTP_X_FORWARDED_FOR` key and the attacker's copy can win. This is the classic bypass
    // of exactly this defence, and jkbase ships a Python buildpack.
    let src = headers(&[
        ("X_Forwarded_For", "1.2.3.4"),
        ("X_Real_IP", "1.2.3.4"),
        ("X_Forwarded_Proto", "http"),
    ]);
    let out = build_forward_headers(&src, client("203.0.113.7"), false);
    for name in ["x_forwarded_for", "x_real_ip", "x_forwarded_proto"] {
        assert!(
            out.get(name).is_none(),
            "{name} reached the backend and can collide with the real one under CGI folding"
        );
    }
    assert_eq!(out["x-forwarded-for"], "203.0.113.7");
}

#[test]
fn duplicate_and_mixed_case_identity_headers_collapse_to_the_verified_one() {
    // An appending proxy would leave the attacker's value first; a strip that removed only the
    // FIRST duplicate would leave a second behind. Exactly one value must survive.
    let mut src = hyper::HeaderMap::new();
    for (n, v) in [
        ("x-forwarded-for", "1.1.1.1"),
        ("x-forwarded-for", "2.2.2.2"),
    ] {
        src.append(
            hyper::header::HeaderName::from_bytes(n.as_bytes()).unwrap(),
            hyper::header::HeaderValue::from_str(v).unwrap(),
        );
    }
    src.append(
        hyper::header::HeaderName::from_bytes(b"X-ForWarded-For").unwrap(),
        hyper::header::HeaderValue::from_static("3.3.3.3"),
    );
    let out = build_forward_headers(&src, client("203.0.113.7"), false);
    let vals: Vec<_> = out.get_all("x-forwarded-for").iter().collect();
    assert_eq!(
        vals.len(),
        1,
        "more than one X-Forwarded-For reached the backend"
    );
    assert_eq!(vals[0], "203.0.113.7");
}

#[test]
fn spoofed_client_identity_is_replaced_not_appended() {
    // The whole point: a tenant reading X-Forwarded-For naively must not be able to be lied
    // to. An APPENDING proxy would leave "1.2.3.4" as the first entry and hand a naive
    // `split(',').next()` the attacker's value.
    let src = headers(&[
        ("x-forwarded-for", "1.2.3.4"),
        ("X-Real-IP", "1.2.3.4"),
        ("Forwarded", "for=1.2.3.4"),
        ("x-forwarded-proto", "http"),
    ]);
    let out = build_forward_headers(&src, client("203.0.113.7"), false);

    for name in [
        "x-forwarded-for",
        "x-real-ip",
        "forwarded",
        "x-forwarded-proto",
    ] {
        assert_eq!(
            out.get_all(name).iter().count(),
            1,
            "{name} must be a single authoritative value, never a chain"
        );
    }
    assert_eq!(out["x-forwarded-for"], "203.0.113.7");
    assert_eq!(out["x-real-ip"], "203.0.113.7");
    assert_eq!(out["forwarded"], "for=203.0.113.7");
    assert_eq!(out["x-forwarded-proto"], "https");
}

#[test]
fn spoofed_site_header_is_still_dropped() {
    let out = build_forward_headers(
        &headers(&[(SITE_HEADER, "other")]),
        client("203.0.113.7"),
        false,
    );
    assert!(out.get(SITE_HEADER).is_none());
}

#[test]
fn ipv6_forwarded_node_is_bracketed_and_quoted() {
    // RFC 7239: a bare v6 literal contains the parameter separator, so parsers truncate it
    // at the first colon and every v6 client is attributed to "2001".
    assert_eq!(
        forwarded_node("2001:db8::1".parse().unwrap()),
        "for=\"[2001:db8::1]\""
    );
    assert_eq!(
        forwarded_node("203.0.113.7".parse().unwrap()),
        "for=203.0.113.7"
    );

    let out = build_forward_headers(&hyper::HeaderMap::new(), client("2001:db8::1"), false);
    assert_eq!(out["x-forwarded-for"], "2001:db8::1");
    assert_eq!(out["forwarded"], "for=\"[2001:db8::1]\"");
}

#[test]
fn host_is_dropped_only_for_ip_addressed_backends() {
    let src = headers(&[("host", "app.jkbase.app")]);
    // Tenant VM: keeps Host (in-app virtual-host routing depends on it).
    assert!(
        build_forward_headers(&src, client("203.0.113.7"), false)
            .get("host")
            .is_some()
    );
    // Control API, addressed by IP: Host is meaningless.
    assert!(
        build_forward_headers(&src, client("203.0.113.7"), true)
            .get("host")
            .is_none()
    );
}

#[test]
fn identity_header_match_is_case_insensitive() {
    assert!(is_client_identity_header("X-Forwarded-For"));
    assert!(is_client_identity_header("x-real-ip"));
    assert!(is_client_identity_header("FORWARDED"));
    assert!(!is_client_identity_header("x-forwarded-for-real"));
    assert!(!is_client_identity_header("user-agent"));
}

#[test]
fn subdomain_extraction() {
    assert_eq!(
        extract_subdomain("my-app.jkbase.app", "jkbase.app"),
        Some("my-app".to_string())
    );
    assert_eq!(
        extract_subdomain("api.jkbase.app", "jkbase.app"),
        Some("api".to_string())
    );
    assert_eq!(extract_subdomain("jkbase.app", "jkbase.app"), None);
    assert_eq!(
        extract_subdomain("console.jkbase.app", "jkbase.app"),
        Some("console".to_string())
    );
    assert_eq!(
        extract_subdomain("custom.example.com", "jkbase.app"),
        Some("custom.example.com".to_string())
    );
}

// (is_upgrade_request + header sanitization are tested in `jkbase-wsproxy`.)

/// Full proxy-side resolution of a raw `Host` header, as `proxy_request` does it.
fn route(map: &HashMap<String, DomainTarget>, host_header: &str) -> Option<String> {
    let hostname = request_hostname(host_header);
    let key = match extract_subdomain(&hostname, "jkbase.app").as_deref() {
        None | Some("www") => "www".to_string(),
        Some(sub) => sub.to_string(),
    };
    resolve_domain(map, &key, is_platform_host(&hostname, "jkbase.app"))
        .map(|(k, t)| format!("{k}->{}", t.project_id))
}

fn target(project: &str) -> DomainTarget {
    DomainTarget {
        project_id: project.into(),
        site: None,
        acme_delegation: None,
    }
}

#[test]
fn wildcard_is_a_single_label_fallback_behind_exact_hosts() {
    let mut map = HashMap::new();
    map.insert("*.play.develup.win".to_string(), target("develup"));
    map.insert("special.play.develup.win".to_string(), target("other"));

    // Any one label under the base → the wildcard owner, keyed by the wildcard.
    assert_eq!(
        route(&map, "abc123.play.develup.win").as_deref(),
        Some("*.play.develup.win->develup")
    );
    // Exact beats wildcard.
    assert_eq!(
        route(&map, "special.play.develup.win").as_deref(),
        Some("special.play.develup.win->other")
    );
    // An exact host registered AFTER the wildcard still wins (no caching of the
    // fallback: every request re-does the exact lookup first).
    assert_eq!(
        route(&map, "late.play.develup.win").as_deref(),
        Some("*.play.develup.win->develup")
    );
    map.insert("late.play.develup.win".to_string(), target("latecomer"));
    assert_eq!(
        route(&map, "late.play.develup.win").as_deref(),
        Some("late.play.develup.win->latecomer")
    );
    // Single-level only (RFC 6125): not deeper, not the base itself.
    assert_eq!(route(&map, "a.b.play.develup.win"), None);
    assert_eq!(route(&map, "play.develup.win"), None);
    // A literal `*` host never addresses the wildcard registration directly.
    assert_eq!(route(&map, "*.play.develup.win"), None);
}

#[test]
fn wildcard_match_ignores_port_case_and_root_dot() {
    let mut map = HashMap::new();
    map.insert("*.play.develup.win".to_string(), target("develup"));
    for h in [
        "abc.play.develup.win:8080",
        "ABC.Play.DevelUp.WIN",
        "abc.play.develup.win.",
        "Abc.Play.Develup.Win.:443",
    ] {
        assert_eq!(
            route(&map, h).as_deref(),
            Some("*.play.develup.win->develup"),
            "{h}"
        );
    }
}

#[test]
fn platform_hosts_never_fall_back_to_a_wildcard() {
    let mut map = HashMap::new();
    map.insert("myapp".to_string(), target("myapp"));
    // Unreachable through control (validation), planted here to prove the proxy
    // never consults a wildcard for a platform host even if one existed.
    map.insert("*.jkbase.app".to_string(), target("rogue"));
    map.insert("*.b.jkbase.app".to_string(), target("rogue"));
    assert_eq!(
        route(&map, "MyApp.jkbase.app").as_deref(),
        Some("myapp->myapp")
    );
    assert_eq!(route(&map, "unclaimed.jkbase.app"), None);
    assert_eq!(route(&map, "a.b.jkbase.app"), None);
}

// The apex and "www" both map to the "www" landing project's host-key.
#[test]
fn host_key_normalizes_apex_and_www() {
    let key = |h: &str| match extract_subdomain(h, "jkbase.app").as_deref() {
        None | Some("www") => "www".to_string(),
        Some(sub) => sub.to_string(),
    };
    assert_eq!(key("jkbase.app"), "www");
    assert_eq!(key("www.jkbase.app"), "www");
    assert_eq!(key("docs.jkbase.app"), "docs");
    assert_eq!(key("docs.example.com"), "docs.example.com");
}

/// An inner body that yields each queued buffer as a data frame, then ends.
struct FramesBody(Vec<Bytes>);
impl Body for FramesBody {
    type Data = Bytes;
    type Error = std::io::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        if self.0.is_empty() {
            Poll::Ready(None)
        } else {
            Poll::Ready(Some(Ok(Frame::data(self.0.remove(0)))))
        }
    }
}

fn counting_stamp() -> (
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<dyn Fn() + Send + Sync>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let hits = Arc::new(AtomicUsize::new(0));
    let cb = {
        let hits = hits.clone();
        Arc::new(move || {
            hits.fetch_add(1, Ordering::SeqCst);
        }) as Arc<dyn Fn() + Send + Sync>
    };
    (hits, cb)
}

// A FRESH stream (last seeded at construction) adds NO extra stamp — the request-start stamp
// already covers t=0, so a short/normal response within the interval never re-stamps.
#[tokio::test]
async fn activity_body_fresh_stream_adds_no_stamp() {
    use std::sync::atomic::Ordering;
    let (hits, stamp) = counting_stamp();
    let inner = FramesBody(vec![Bytes::from_static(b"a"), Bytes::from_static(b"b")]);
    let mut body = ActivityBody::new(inner, stamp);
    while let Some(frame) = body.frame().await {
        frame.unwrap();
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a fresh short stream is covered by the request-start stamp and must add none"
    );
}

// A stream that has OUTLIVED the interval re-stamps on its next data frame, then throttles:
// the second frame (within the reset window) is suppressed.
#[tokio::test]
async fn activity_body_restamps_once_past_interval() {
    use std::sync::atomic::Ordering;
    let (hits, stamp) = counting_stamp();
    let inner = FramesBody(vec![Bytes::from_static(b"a"), Bytes::from_static(b"b")]);
    // Seed `last` well into the past so the first data frame is due.
    let aged = Instant::now()
        .checked_sub(jkbase_wsproxy::ACTIVITY_STAMP_INTERVAL * 2)
        .expect("monotonic clock older than 60s");
    let mut body = ActivityBody {
        inner,
        stamp,
        last: aged,
    };
    while let Some(frame) = body.frame().await {
        frame.unwrap();
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "a stream past the interval re-stamps once; the next frame is throttled"
    );
}

// A trailers-only / empty body carries no traffic, so it must NOT stamp even when aged.
#[tokio::test]
async fn activity_body_ignores_trailers_only_frame() {
    use std::sync::atomic::Ordering;
    let (hits, stamp) = counting_stamp();
    let aged = Instant::now()
        .checked_sub(jkbase_wsproxy::ACTIVITY_STAMP_INTERVAL * 2)
        .expect("monotonic clock older than 60s");
    let mut body = ActivityBody {
        inner: FramesBody(vec![]),
        stamp,
        last: aged,
    };
    while let Some(frame) = body.frame().await {
        frame.unwrap();
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "no data frame → no stamp");
}

#[test]
fn every_edge_stamp_the_agent_fences_on_is_stamped() {
    // The agent tells an edge-forwarded request from a host call by these headers alone, so the
    // proxy must stamp every one of them on every forward — whatever the client sent.
    for src in [
        headers(&[]),
        headers(&[(
            "Connection",
            "x-forwarded-for, x-real-ip, forwarded, x-forwarded-proto",
        )]),
    ] {
        let out = build_forward_headers(&src, client("203.0.113.7"), false);
        for h in jkbase_common::EDGE_STAMPED_HEADERS {
            assert!(out.contains_key(h), "{h} not stamped");
        }
    }
}

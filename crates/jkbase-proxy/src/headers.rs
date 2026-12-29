//! What a backend may believe about its client: the verified [`ClientInfo`], and the request
//! headers rebuilt so every client-identity header is the proxy's, never the wire's.

use crate::SITE_HEADER;
use jkbase_common::cdn::ORIGIN_SECRET_HEADER;

/// The verified facts about a client connection that a backend cannot otherwise learn: who
/// connected, and over what scheme. Sourced from the accepted socket and the listener that
/// accepted it — never from anything on the wire.
///
/// **"Verified" means unforgeable, NOT "external" — the address can be RFC1918.** A tenant VM may
/// reach the proxy on the public IP (that is how a guest talks to `storage.`/`api.`/its own site;
/// `tools/setup-bridge.sh` ACCEPTs guest→`$PUB_IP`:80,443 from the runtime bridge). That traffic
/// is delivered locally via INPUT, so nat POSTROUTING's `-o $PUB_IFACE` MASQUERADE never matches
/// and `peer.ip()` is the guest's `172.16.0.N`.
///
/// So one tenant can make another tenant's app observe a private source address, simply by curling
/// it from inside its own VM. The L2 source guard pins the octet, so tenant A cannot impersonate
/// B's specific address or `127.0.0.1` — but it can always present *a* private one. Any app that
/// treats RFC1918 as "internal, therefore trusted" (the usual way `/metrics`, `/admin` and debug
/// routes get gated) is exposed cross-tenant. **Tenant-facing docs must say: do not use
/// private-range as a trust signal; this header authenticates WHO, never WHERE-FROM.**
#[derive(Debug, Clone, Copy)]
pub struct ClientInfo {
    pub ip: std::net::IpAddr,
    /// `"https"` or `"http"` — which listener took the connection, not a client claim.
    pub proto: &'static str,
}

/// Headers that name the CLIENT. The proxy is the sole authority for every one of them — a client
/// can set any of these on the wire, so an inbound copy is unauthenticated and must never reach a
/// backend (the same discipline [`SITE_HEADER`] already gets).
pub(crate) const CLIENT_IDENTITY_HEADERS: [&str; 14] = [
    // The four the proxy STAMPS.
    "x-forwarded-for",
    "x-real-ip",
    "forwarded",
    "x-forwarded-proto",
    // Stripped but NOT stamped — the rest of the `X-Forwarded-*` family. Leaving these
    // attacker-controlled while stamping the scheme is worse than stamping none of the family,
    // because a framework in trusted-proxy mode (Laravel TrustProxies, Symfony setTrustedProxies,
    // Django USE_X_FORWARDED_HOST) builds absolute URLs from host + scheme: a forged
    // `X-Forwarded-Host` plus our authoritative `X-Forwarded-Proto` is a password-reset link
    // pointed at the attacker's domain, carrying the victim's token.
    "x-forwarded-host",
    "x-forwarded-port",
    "x-forwarded-server",
    "via",
    // Stripped but not stamped — CDN/vendor names that MEAN "the client's IP". The near-universal
    // "get the real IP" snippet is an ordered fallback (`CF-Connecting-IP ?? True-Client-IP ??
    // X-Forwarded-For ?? REMOTE_ADDR`), so a tenant using it reads one of these FIRST and is fully
    // spoofable — precisely the outcome this whole mechanism exists to prevent. jkbase is not
    // behind any of these CDNs, so an inbound copy is always a forgery.
    "cf-connecting-ip",
    "true-client-ip",
    "x-client-ip",
    "x-cluster-client-ip",
    "x-original-forwarded-for",
    "x-envoy-external-address",
];

/// Lowercase and fold `_` to `-`. CGI-style environments (WSGI, CGI, nginx with
/// `underscores_in_headers on`) fold the other way, so `X_Forwarded_For` and `X-Forwarded-For`
/// collapse to one `HTTP_X_FORWARDED_FOR` key and the attacker's copy can win the collision.
pub(crate) fn fold_underscores(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}

/// Drop any `Connection` token that names a header the PROXY is authoritative for, keeping the
/// rest (notably `upgrade`, which the WebSocket handshake needs). Returns `None` when nothing
/// legitimate remains, so the header is omitted entirely rather than sent empty.
pub(crate) fn sanitize_connection(
    value: &hyper::header::HeaderValue,
) -> Option<hyper::header::HeaderValue> {
    let raw = value.to_str().ok()?;
    let kept: Vec<&str> = raw
        .split(',')
        .map(|t| t.trim())
        .filter(|t| {
            !t.is_empty() && {
                let f = fold_underscores(t);
                f != SITE_HEADER && !CLIENT_IDENTITY_HEADERS.contains(&f.as_str())
            }
        })
        .collect();
    if kept.is_empty() {
        return None;
    }
    hyper::header::HeaderValue::from_str(&kept.join(", ")).ok()
}

pub(crate) fn is_client_identity_header(name: &str) -> bool {
    CLIENT_IDENTITY_HEADERS.contains(&fold_underscores(name).as_str())
}

/// RFC 7239 node identifier: an IPv6 literal must be bracketed AND quoted, because the bare form
/// contains `:`, the parameter separator. Getting this wrong yields a value parsers silently
/// truncate at the first colon — every v6 client would be attributed to `2001`.
pub(crate) fn forwarded_node(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => format!("for={v4}"),
        std::net::IpAddr::V6(v6) => format!("for=\"[{v6}]\""),
    }
}

/// Take what a zone of ours proves itself with to origin ([`ORIGIN_SECRET_HEADER`]) off a request,
/// and return it if it is there once. It is for the files address alone; past here it is a tenant's
/// app that would read it, and could then pass for the CDN, or somebody who tries values.
pub(crate) fn take_origin_secret(
    headers: &mut hyper::HeaderMap,
) -> Option<hyper::header::HeaderValue> {
    let mut all = headers.get_all(ORIGIN_SECRET_HEADER).iter();
    let one = all.next().filter(|_| all.next().is_none()).cloned();
    let its = |k: &&hyper::header::HeaderName| fold_underscores(k.as_str()) == ORIGIN_SECRET_HEADER;
    let found: Vec<_> = headers.keys().filter(its).cloned().collect();
    for name in found {
        headers.remove(name);
    }
    one
}

/// Build the header set for a backend: the client's headers minus everything the proxy is
/// authoritative for, plus the verified client identity.
///
/// **These values REPLACE any inbound ones; they are never appended to.** The conventional proxy
/// behaviour (append to `X-Forwarded-For`, tell the app to read the last entry) hands the backend
/// a list whose leading entries are attacker-chosen, and mis-reading it is one of the most common
/// ways an IP allow/deny list becomes forgeable. jkbase is the only hop in front of a tenant, so
/// the honest representation is a single verified address — and a tenant that reads
/// `X-Forwarded-For` naively still gets the right answer.
///
/// `drop_host` is for backends addressed by IP (the control API), where the client's `Host` is
/// meaningless; a tenant VM keeps it, since in-app virtual-host routing depends on it.
pub(crate) fn build_forward_headers(
    src: &hyper::HeaderMap,
    client: ClientInfo,
    drop_host: bool,
) -> hyper::HeaderMap {
    let mut out = hyper::HeaderMap::with_capacity(src.len() + CLIENT_IDENTITY_HEADERS.len());
    for (key, value) in src {
        let name = key.as_str();
        if drop_host && name == "host" {
            continue;
        }
        // SITE_HEADER goes through the SAME underscore folding as the identity headers — it is
        // the identical CGI-folding class, and the proxy is equally the sole authority for it.
        if fold_underscores(name) == SITE_HEADER || is_client_identity_header(name) {
            continue;
        }
        // `Connection` names the headers that are hop-by-hop FOR THIS HOP, and RFC 7230 §6.1 says
        // a recipient must remove them. Forwarded verbatim, it hands the client a switch that
        // DELETES our stamped headers at a conforming backend (Go's httputil.ReverseProxy and much
        // middleware honour it): `Connection: keep-alive, x-real-ip, x-forwarded-for` and the
        // identity never arrives. Not a forged value — full client control over whether identity
        // arrives at all, which collapses every attacker into one "unknown IP" bucket and breaks
        // the same rate-limiters and blocklists the stamping exists to enable.
        //
        // Sanitized rather than dropped: `Connection: upgrade` is load-bearing for the WebSocket
        // handshake, so only tokens naming a header we are authoritative for are removed.
        if name == "connection" {
            if let Some(v) = sanitize_connection(value) {
                out.append(key.clone(), v);
            }
            continue;
        }
        out.append(key.clone(), value.clone());
    }

    // An IP's Display output is always a valid header value, but take the fallible path anyway:
    // a panic here would be on every request.
    let ip = client.ip.to_string();
    if let Ok(v) = hyper::header::HeaderValue::from_str(&ip) {
        out.insert("x-forwarded-for", v.clone());
        out.insert("x-real-ip", v);
    }
    if let Ok(v) = hyper::header::HeaderValue::from_str(&forwarded_node(client.ip)) {
        out.insert("forwarded", v);
    }
    if let Ok(v) = hyper::header::HeaderValue::from_str(client.proto) {
        out.insert("x-forwarded-proto", v);
    }
    out
}

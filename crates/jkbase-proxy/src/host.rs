//! Host → routing key: hostname normalisation, platform-host tests, and domain-map resolution.

use crate::DomainTarget;
use std::collections::HashMap;

/// The routing hostname of a `Host` header: port dropped, then normalized (lowercase,
/// no root dot) so it matches the canonical keys control stores.
pub(crate) fn request_hostname(host_header: &str) -> String {
    jkbase_common::routing::normalize_host(host_header.split(':').next().unwrap_or(""))
}

pub(crate) fn is_platform_host(hostname: &str, platform_domain: &str) -> bool {
    hostname == platform_domain || hostname.ends_with(&format!(".{platform_domain}"))
}

/// Host-key → (the domain-map key that matched, its target). Precedence, all O(1):
///   1. the exact key — platform labels and exact custom hosts ALWAYS win, including an
///      exact host another tenant registered after a covering wildcard;
///   2. off-platform only: the ONE single-label wildcard key (`abc.sub.example.com` →
///      `*.sub.example.com`; never `*.example.com`, never for `a.b.sub.example.com`).
///
/// The matched key (not the request host) is what `routes` is keyed by. A host that
/// itself contains `*` resolves to nothing, so a literal `Host: *.sub.example.com`
/// can't address a wildcard registration as if it were an exact one.
pub(crate) fn resolve_domain(
    map: &HashMap<String, DomainTarget>,
    host_key: &str,
    on_platform: bool,
) -> Option<(String, DomainTarget)> {
    if host_key.contains('*') {
        return None;
    }
    if let Some(t) = map.get(host_key) {
        return Some((host_key.to_string(), t.clone()));
    }
    if on_platform {
        return None;
    }
    let key = jkbase_common::routing::wildcard_key(host_key)?;
    let t = map.get(&key)?.clone();
    Some((key, t))
}

pub(crate) fn extract_subdomain(hostname: &str, platform_domain: &str) -> Option<String> {
    let suffix = format!(".{platform_domain}");
    if let Some(subdomain) = hostname.strip_suffix(&suffix) {
        Some(subdomain.to_string())
    } else if hostname == platform_domain {
        None
    } else {
        Some(hostname.to_string())
    }
}

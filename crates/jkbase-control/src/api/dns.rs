//! DNS lookups for domain verification (DNS-over-HTTPS).

use super::*;

/// Whether `_jkbase-challenge.<name>` carries the `expected` TXT token. `Err` = the
/// lookup failed (retryable; not evidence either way).
pub(super) async fn dns_txt_contains(state: &AppState, name: &str, expected: &str) -> anyhow::Result<bool> {
    let answers = (state.dns_lookup)(format!("_jkbase-challenge.{name}"), "TXT").await?;
    Ok(answers.iter().any(|data| {
        // TXT data is returned quoted, and may be chunked: "abc" "def".
        let joined: String = data
            .split_whitespace()
            .map(|chunk| chunk.trim_matches('"'))
            .collect();
        joined == expected || data.trim_matches('"') == expected
    }))
}

/// Whether `name` is a CNAME to exactly `target` (case/root-dot insensitive). `Err` =
/// the lookup failed.
pub(super) async fn dns_cname_is(state: &AppState, name: &str, target: &str) -> anyhow::Result<bool> {
    let want = jkbase_common::routing::normalize_host(target);
    Ok((state.dns_lookup)(name.to_string(), "CNAME")
        .await?
        .iter()
        .any(|data| jkbase_common::routing::normalize_host(data.trim()) == want))
}

/// One DoH round trip, connect included. The cert manager awaits lookups inside its
/// serial reconcile pass (the one that also renews the platform certs), so a stalled
/// resolver must fail fast rather than wedge it.
const DOH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Default [`DnsLookup`]: DNS-over-HTTPS (Cloudflare JSON API) over one shared,
/// timeout-bounded client. `Ok` only for NOERROR / NXDOMAIN; transport, HTTP, parse and
/// resolver errors (SERVFAIL, REFUSED, …) are `Err`. `name` is always a validated LDH
/// name built server-side.
pub async fn doh_lookup(name: String, rtype: &'static str) -> anyhow::Result<Vec<String>> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    // Only answers of the asked type: a TXT query through a CNAME also returns the
    // CNAME hop, whose data must not be read as a TXT token (and vice versa).
    let want = match rtype {
        // Through a CNAME these are its target's, which is what a client connects to.
        "A" => 1,
        "AAAA" => 28,
        "TXT" => 16,
        "CNAME" => 5,
        "SRV" => 33,
        "CAA" => 257,
        _ => anyhow::bail!("unsupported DNS record type {rtype}"),
    };
    let client = CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(DOH_TIMEOUT)
            .connect_timeout(DOH_TIMEOUT)
            .build()
            .unwrap_or_default()
    });
    let json: serde_json::Value = client
        .get("https://cloudflare-dns.com/dns-query")
        .query(&[("name", name.as_str()), ("type", rtype)])
        .header("accept", "application/dns-json")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    // RFC 1035 RCODE: 0 NOERROR, 3 NXDOMAIN are answers; anything else (2 SERVFAIL
    // included — e.g. the tenant's nameservers are down) is a failed lookup.
    match json["Status"].as_u64() {
        Some(0 | 3) => {}
        other => anyhow::bail!("DoH lookup of {name} {rtype} failed (rcode {other:?})"),
    }
    Ok(json["Answer"]
        .as_array()
        .map(|answers| {
            answers
                .iter()
                .filter(|a| a["type"].as_u64() == Some(want))
                .filter_map(|a| a["data"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

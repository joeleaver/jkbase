//! AWS Signature Version 4 for the jkbase S3-compatible object store — the **one**
//! canonicalisation shared by every party so none can diverge: the server verify
//! path ([`verify_header`] / [`verify_presigned`]), the agent's own-bucket sign
//! path, and the tenant-facing `jkbase-objectstore-client`. A leaf crate (pure
//! `hmac`/`sha2`, no other deps) precisely so a tenant SDK can sign without pulling
//! in the server surface, while staying byte-identical to what the server verifies.
//!
//! [`sign_header`] / [`presign`] produce a signature; [`verify_header`] /
//! [`verify_presigned`] check one against the access key's secret (+ expiry, for
//! presigned). Canonicalisation follows the SigV4 spec (header-auth signs
//! `host;x-amz-content-sha256;x-amz-date`; presign signs `host` only). The
//! `cross_vector` tests pin the exact signatures the JS SDK
//! (`sdk/js/objectstore.test.mjs`) and the Rust client must reproduce.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

mod chunked;
pub use chunked::ChunkSigner;

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const SERVICE: &str = "s3";
const AWS_REQUEST: &str = "aws4_request";

type HmacSha256 = Hmac<Sha256>;

fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut m = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
    m.update(data);
    m.finalize().into_bytes().into()
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        s.push(char::from_digit((b & 0xf) as u32, 16).unwrap());
    }
    s
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// Length-checked constant-time compare (don't leak signature bytes via timing).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// RFC 3986 percent-encoding as SigV4 requires (encode everything but the
/// unreserved set; `/` is left intact in paths when `encode_slash` is false).
///
/// Public so the tenant client can build the on-the-wire request-target (path with
/// `encode_slash=false`, query keys/values with `encode_slash=true`) using the *same*
/// encoder it signs with — guaranteeing the bytes the server canonicalises match the
/// bytes that were signed, for any key (spaces, `%`, unicode, …).
pub fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b'/' if !encode_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The four-step SigV4 signing key derivation.
fn signing_key(secret: &str, date: &str, region: &str) -> [u8; 32] {
    let k = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let k = hmac(&k, region.as_bytes());
    let k = hmac(&k, SERVICE.as_bytes());
    hmac(&k, AWS_REQUEST.as_bytes())
}

/// Sorted, percent-encoded `k=v&...` canonical query string, optionally excluding
/// one key (the signature itself, which isn't part of what it signs).
/// The canonical (sorted, percent-encoded) query string SigV4 signs over. Exposed so a
/// signing client can build a wire query byte-identical to the signed one (pass the same
/// pairs to [`sign_header`]); `exclude` drops a key (e.g. `X-Amz-Signature` for presign).
pub fn canonical_query(pairs: &[(String, String)], exclude: &str) -> String {
    let mut enc: Vec<(String, String)> = pairs
        .iter()
        .filter(|(k, _)| k != exclude)
        .map(|(k, v)| (uri_encode(k, true), uri_encode(v, true)))
        .collect();
    enc.sort();
    enc.into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn build_canonical_request(method: &str, path: &str, cquery: &str, host: &str) -> String {
    // host is the only signed header; payload is unsigned for presigned URLs.
    format!(
        "{method}\n{}\n{cquery}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD",
        uri_encode(path, false)
    )
}

/// Break a Unix timestamp into UTC `(year, month, day, hour, min, sec)` — dependency-free
/// (Howard Hinnant's `civil_from_days`), so `jkbase-common` stays light for the musl agent.
fn civil(now_unix: u64) -> (i64, u32, u32, u32, u32, u32) {
    let secs = now_unix as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    );
    // days since 1970-01-01 → civil date
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, hh, mm, ss)
}

fn date_stamp(now_unix: u64) -> String {
    let (y, m, d, ..) = civil(now_unix);
    format!("{y:04}{m:02}{d:02}")
}

fn amz_date(now_unix: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(now_unix);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

fn parse_amz_date(s: &str) -> Option<u64> {
    // "YYYYMMDDTHHMMSSZ" → unix seconds (UTC). Manual parse keeps common dep-free.
    let b = s.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(4..6)?, num(6..8)?);
    let (h, mi, sec) = (num(9..11)?, num(11..13)?, num(13..15)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    // civil date → days since 1970 (inverse of `civil`).
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy.rem_euclid(400);
    let mp = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + mi * 60 + sec).ok()
}

/// Mint a presigned URL `"<encoded-path>?<query>"` valid for `expires_secs` from `now_unix`.
/// The path is returned percent-encoded (the same form the signature covers), so the URL is
/// usable verbatim and verifies after the server percent-decodes it.
#[allow(clippy::too_many_arguments)] // inherent to a SigV4 signer; all distinct inputs
pub fn presign(
    method: &str,
    host: &str,
    path: &str,
    access_key: &str,
    secret: &str,
    region: &str,
    expires_secs: u64,
    now_unix: u64,
) -> String {
    let date = date_stamp(now_unix);
    let amzd = amz_date(now_unix);
    let scope = format!("{date}/{region}/{SERVICE}/{AWS_REQUEST}");
    let mut params = vec![
        ("X-Amz-Algorithm".to_string(), ALGORITHM.to_string()),
        (
            "X-Amz-Credential".to_string(),
            format!("{access_key}/{scope}"),
        ),
        ("X-Amz-Date".to_string(), amzd.clone()),
        ("X-Amz-Expires".to_string(), expires_secs.to_string()),
        ("X-Amz-SignedHeaders".to_string(), "host".to_string()),
    ];
    let cquery = canonical_query(&params, "");
    let creq = build_canonical_request(method, path, &cquery, host);
    let sts = format!(
        "{ALGORITHM}\n{amzd}\n{scope}\n{}",
        sha256_hex(creq.as_bytes())
    );
    let sig = hex(&hmac(&signing_key(secret, &date, region), sts.as_bytes()));
    params.push(("X-Amz-Signature".to_string(), sig));
    let qs = params
        .iter()
        .map(|(k, v)| format!("{}={}", uri_encode(k, true), uri_encode(v, true)))
        .collect::<Vec<_>>()
        .join("&");
    // Return the ENCODED path — the same form the signature covers (build_canonical_request
    // signs `uri_encode(path, false)`). Returning the raw path would put literal bytes
    // (spaces, `%`, …) in the URL that an HTTP client re-encodes differently, so the
    // signature would not verify.
    format!("{}?{qs}", uri_encode(path, false))
}

/// Validate a presigned request. `query` is the request's parsed query params.
/// `lookup_secret` resolves an access-key id to its secret. Returns the access-key
/// id on success.
pub fn verify_presigned(
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    lookup_secret: impl Fn(&str) -> Option<String>,
    now_unix: u64,
) -> Result<String, String> {
    let get = |k: &str| {
        query
            .iter()
            .find(|(qk, _)| qk == k)
            .map(|(_, v)| v.as_str())
    };
    let cred = get("X-Amz-Credential").ok_or("missing X-Amz-Credential")?;
    let amzd = get("X-Amz-Date").ok_or("missing X-Amz-Date")?;
    let expires: u64 = get("X-Amz-Expires")
        .ok_or("missing X-Amz-Expires")?
        .parse()
        .map_err(|_| "bad X-Amz-Expires")?;
    // Bound the lifetime like AWS (max 7 days): an unbounded X-Amz-Expires would mint a
    // forever-valid bearer grant to the object for anyone who captures the URL.
    if expires == 0 || expires > 604_800 {
        return Err("X-Amz-Expires out of range (1..=604800)".into());
    }
    let provided = get("X-Amz-Signature").ok_or("missing X-Amz-Signature")?;

    let parts: Vec<&str> = cred.split('/').collect();
    if parts.len() != 5 || parts[3] != SERVICE || parts[4] != AWS_REQUEST {
        return Err("malformed X-Amz-Credential".into());
    }
    let (access_key, date, region) = (parts[0], parts[1], parts[2]);
    let secret = lookup_secret(access_key).ok_or("unknown access key")?;

    let signed_at = parse_amz_date(amzd).ok_or("bad X-Amz-Date")?;
    // Reject a future-dated signature (small skew allowed) so a URL can't be pre-minted
    // to become "valid from now" for its full lifetime.
    if signed_at > now_unix.saturating_add(300) {
        return Err("X-Amz-Date is in the future".into());
    }
    if now_unix > signed_at.saturating_add(expires) {
        return Err("presigned URL expired".into());
    }

    let cquery = canonical_query(query, "X-Amz-Signature");
    let creq = build_canonical_request(method, path, &cquery, host);
    let scope = format!("{date}/{region}/{SERVICE}/{AWS_REQUEST}");
    let sts = format!(
        "{ALGORITHM}\n{amzd}\n{scope}\n{}",
        sha256_hex(creq.as_bytes())
    );
    let sig = hex(&hmac(&signing_key(&secret, date, region), sts.as_bytes()));

    if ct_eq(sig.as_bytes(), provided.as_bytes()) {
        Ok(access_key.to_string())
    } else {
        Err("signature mismatch".into())
    }
}

/// Sign a request with an `Authorization: AWS4-HMAC-SHA256 ...` header, signing the
/// minimal common header set (host;x-amz-content-sha256;x-amz-date). Returns
/// `(authorization_header_value, x_amz_date)`; the caller also sets
/// `X-Amz-Content-Sha256: <payload_hash>` and `Host`.
#[allow(clippy::too_many_arguments)]
pub fn sign_header(
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    payload_hash: &str,
    access_key: &str,
    secret: &str,
    region: &str,
    now_unix: u64,
) -> (String, String) {
    sign_header_with(
        method,
        host,
        path,
        query,
        payload_hash,
        &[],
        access_key,
        secret,
        region,
        now_unix,
    )
}

/// [`sign_header`] that also signs `extra` headers. S3 refuses a request carrying an
/// `x-amz-*` header it didn't sign (storage class, object-lock dates, checksums), and signing
/// `content-md5` / `range` binds them too. Names must be lower-case and must not repeat the
/// three always-signed ones; values are signed trimmed, as SigV4 canonicalises them. The
/// caller sends exactly these headers with these values.
#[allow(clippy::too_many_arguments)]
pub fn sign_header_with(
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    payload_hash: &str,
    extra: &[(&str, &str)],
    access_key: &str,
    secret: &str,
    region: &str,
    now_unix: u64,
) -> (String, String) {
    let amzd = amz_date(now_unix);
    let date = date_stamp(now_unix);
    let scope = format!("{date}/{region}/{SERVICE}/{AWS_REQUEST}");
    let mut headers: Vec<(String, String)> = vec![
        ("host".into(), host.to_string()),
        ("x-amz-content-sha256".into(), payload_hash.to_string()),
        ("x-amz-date".into(), amzd.clone()),
    ];
    for (k, v) in extra {
        debug_assert!(
            k.bytes().all(|b| !b.is_ascii_uppercase()),
            "header names must be lower-case"
        );
        // SigV4 also collapses inner runs of spaces; no value we sign has any.
        debug_assert!(!v.trim().contains("  "), "header {k} has a run of spaces");
        headers.push((k.to_string(), v.trim().to_string()));
    }
    headers.sort();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let cquery = canonical_query(query, "");
    let creq = format!(
        "{method}\n{}\n{cquery}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        uri_encode(path, false)
    );
    let sts = format!(
        "{ALGORITHM}\n{amzd}\n{scope}\n{}",
        sha256_hex(creq.as_bytes())
    );
    let sig = hex(&hmac(&signing_key(secret, &date, region), sts.as_bytes()));
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={sig}"
    );
    (auth, amzd)
}

/// The names an `Authorization` header's signature covers (`a;b;c`), as [`verify_header`] reads
/// them. That verifies them, not that a header is among them: who acts on one must look.
pub fn signed_headers(authorization: &str) -> Option<&str> {
    let parts = authorization.strip_prefix("AWS4-HMAC-SHA256")?.split(',');
    parts
        .filter_map(|part| part.trim().strip_prefix("SignedHeaders="))
        .next_back()
}

/// Verify an `Authorization`-header SigV4 request. `headers` holds the request's
/// headers by lowercased name (must include the ones in SignedHeaders, e.g.
/// `x-amz-date`); `host` is supplied separately. Returns the access-key id.
#[allow(clippy::too_many_arguments)] // inherent to a SigV4 verifier; all distinct inputs
pub fn verify_header(
    method: &str,
    host: &str,
    path: &str,
    query: &[(String, String)],
    headers: &HashMap<String, String>,
    authorization: &str,
    lookup_secret: impl Fn(&str) -> Option<String>,
    now_unix: u64,
) -> Result<String, String> {
    let rest = authorization
        .strip_prefix("AWS4-HMAC-SHA256")
        .ok_or("not an AWS4-HMAC-SHA256 authorization")?
        .trim();
    let (mut cred, mut sig) = (None, None);
    for part in rest.split(',') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("Credential=") {
            cred = Some(v);
        } else if let Some(v) = part.strip_prefix("Signature=") {
            sig = Some(v);
        }
    }
    let cred = cred.ok_or("missing Credential")?;
    let signed_headers = signed_headers(authorization).ok_or("missing SignedHeaders")?;
    let provided = sig.ok_or("missing Signature")?;

    let cp: Vec<&str> = cred.split('/').collect();
    if cp.len() != 5 || cp[3] != SERVICE || cp[4] != AWS_REQUEST {
        return Err("malformed Credential".into());
    }
    let (access_key, date, region) = (cp[0], cp[1], cp[2]);
    let secret = lookup_secret(access_key).ok_or("unknown access key")?;

    let amzd = headers.get("x-amz-date").ok_or("missing x-amz-date")?;
    let signed_at = parse_amz_date(amzd).ok_or("bad x-amz-date")?;
    let skew = now_unix.abs_diff(signed_at);
    if skew > 900 {
        return Err("request time too skewed".into());
    }
    let payload_hash = headers
        .get("x-amz-content-sha256")
        .map(String::as_str)
        .unwrap_or("UNSIGNED-PAYLOAD");

    let mut canonical_headers = String::new();
    for h in signed_headers.split(';') {
        let val = if h == "host" {
            host
        } else {
            headers.get(h).map(String::as_str).unwrap_or("")
        };
        canonical_headers.push_str(&format!("{h}:{}\n", val.trim()));
    }
    let cquery = canonical_query(query, "");
    let creq = format!(
        "{method}\n{}\n{cquery}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        uri_encode(path, false)
    );
    let scope = format!("{date}/{region}/{SERVICE}/{AWS_REQUEST}");
    let sts = format!(
        "{ALGORITHM}\n{amzd}\n{scope}\n{}",
        sha256_hex(creq.as_bytes())
    );
    let computed = hex(&hmac(&signing_key(&secret, date, region), sts.as_bytes()));

    if ct_eq(computed.as_bytes(), provided.as_bytes()) {
        Ok(access_key.to_string())
    } else {
        Err("signature mismatch".into())
    }
}

#[cfg(test)]
mod tests;

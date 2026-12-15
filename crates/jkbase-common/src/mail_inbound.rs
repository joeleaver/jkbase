//! Inbound mail (M4, docs/managed-mail-design.md §4(b), §4(g)): the edge ⇄ server calls the MX
//! makes over the mail-edge socket ([`crate::mail_edge`] has the transport), and the signed POST
//! a project's app receives.
//!
//! The edge decides nothing about tenancy. At RCPT it asks [`PATH_INBOUND_RCPT`] (domain known?
//! local part accepted by the project's rules? room in its quota?), so every refusal is a `550`
//! or `452` in the SMTP session and jkbase never accepts-then-bounces (P0-MAIL-3). Once a message
//! is fsync'd and answered `250` it reports [`PATH_INBOUND_ACCEPTED`] (the ledger and metering),
//! then hands each recipient's copy to [`PATH_INBOUND_DELIVER`]: the server wakes the app, signs
//! and POSTs it, because only the server can wake a VM and only the server holds the project's
//! signing secret (P0-MAIL-7). A copy that can't be delivered within the retry window is
//! reported [`PATH_INBOUND_FAILED`].
//!
//! **The app's POST.** `Content-Type: message/rfc822`, the raw message (unparsed: the host never
//! parses MIME bodies, P0-MAIL-4), and the [`HDR_FROM`]… headers. [`HDR_SIGNATURE`] is
//! `v1=<hex HMAC-SHA256>` over [`canonical`] — every header the app might act on plus the body's
//! SHA-256 — keyed with the project's secret, which its app reads from [`SIGNING_SECRET_ENV`].
//! The app checks it with [`verify`] (or the SDK's helper) and refuses a timestamp more than
//! [`MAX_SIGNATURE_AGE_SECS`] old, so a forged or replayed POST from the internet to the same path
//! is rejected.

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const PATH_INBOUND_RCPT: &str = "/v1/inbound/rcpt";
pub const PATH_INBOUND_ACCEPTED: &str = "/v1/inbound/accepted";
/// Body: one line of [`DeliverMeta`] JSON, `\n`, then the raw message.
pub const PATH_INBOUND_DELIVER: &str = "/v1/inbound/deliver";
pub const PATH_INBOUND_FAILED: &str = "/v1/inbound/failed";
/// The STARTTLS certificate for `mx.{domain}` (its own cert: the edge never holds the platform
/// wildcard's key).
pub const PATH_MX_TLS: &str = "/v1/mx-tls";

/// Inbound message size cap (D9), advertised with `SIZE` and enforced while DATA streams.
pub const MAX_INBOUND_MESSAGE_BYTES: u64 = 25 * 1024 * 1024;
/// Largest [`PATH_INBOUND_DELIVER`] body: the message plus its metadata line.
pub const MAX_DELIVER_BODY: usize = MAX_INBOUND_MESSAGE_BYTES as usize + 64 * 1024;
/// Inbound retry window to a down app (D13).
pub const INBOUND_RETRY_WINDOW_SECS: u64 = 3 * 86_400;

/// The env var holding a project's inbound signing secret, in each of its servers and functions.
pub const SIGNING_SECRET_ENV: &str = "JKBASE_MAIL_SIGNING_SECRET";
pub const HDR_FROM: &str = "Jkbase-Mail-From";
pub const HDR_TO: &str = "Jkbase-Mail-To";
pub const HDR_ID: &str = "Jkbase-Mail-Id";
pub const HDR_AUTH: &str = "Jkbase-Mail-Auth";
pub const HDR_REMOTE_IP: &str = "Jkbase-Mail-Remote-Ip";
pub const HDR_TIMESTAMP: &str = "Jkbase-Mail-Timestamp";
pub const HDR_SIGNATURE: &str = "Jkbase-Signature";
/// A signature older than this is refused by the app.
pub const MAX_SIGNATURE_AGE_SECS: u64 = 300;

/// RCPT TO: may this recipient be accepted? `recipient` is the addr-spec as received.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RcptRequest {
    pub recipient: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum RcptResponse {
    /// Accept: the recipient belongs to `project_id`, whose app takes it.
    Accept {
        project_id: String,
        /// The recipient's domain, canonical (lowercase A-labels).
        domain: String,
        /// Largest message this project takes.
        max_size: u64,
        /// The project's spool ceiling (inbound and outbound together, `mail_queued_bytes`).
        queued_bytes_max: u64,
    },
    /// `550`: never accepted (unknown domain, local part not in the rules, inbound off).
    Reject { reason: RcptReject },
    /// `452`: try later (daily cap, project can't run now).
    Defer { reason: RcptDefer },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RcptReject {
    /// Not one of our mail domains: we are not a relay.
    UnknownDomain,
    /// A mail domain whose project takes no inbound mail, or doesn't take this local part.
    UnknownRecipient,
    /// Not an addr-spec we take (quoted local part, bad domain).
    BadAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RcptDefer {
    /// The project's daily `mail_received` cap is reached.
    DailyCap,
    /// The project is blocked (quota) or can't be woken now.
    Unavailable,
}

/// One accepted recipient of a spooled message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedRecipient {
    pub project_id: String,
    pub recipient: String,
}

/// A message was spooled (fsync'd, answered `250`). Idempotent: a retry after a lost answer is a
/// no-op. Metering and the daily cap count here.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedReport {
    pub in_id: String,
    /// The envelope sender (`""` for the null reverse-path).
    pub envelope_from: String,
    pub remote_ip: String,
    pub size: u64,
    pub recipients: Vec<AcceptedRecipient>,
    pub received_unix: u64,
}

/// One recipient's copy to deliver; the first line of a [`PATH_INBOUND_DELIVER`] body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliverMeta {
    pub in_id: String,
    pub project_id: String,
    pub recipient: String,
    pub envelope_from: String,
    /// The `Authentication-Results` value the edge prepended (one line).
    pub auth_results: String,
    pub remote_ip: String,
    /// SHA-256 of the message, hex: the server checks it before it signs.
    pub body_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DeliverResponse {
    /// The app answered 2xx: delete this copy.
    Delivered,
    /// Try again later (5xx, 408, 429, timeout, the app couldn't be woken).
    Retry { reason: String },
    /// Never deliverable (another 4xx, inbound turned off, the domain changed hands): delete it.
    /// No bounce is sent (we accepted it; P0-MAIL-3).
    Failed { reason: String },
}

/// The copy's retry window ran out.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboundFailedReport {
    pub in_id: String,
    pub project_id: String,
    pub recipient: String,
    /// Content-free (P0-MAIL-10).
    pub reason: String,
}

/// [`PATH_MX_TLS`]'s request: nothing to say.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MxTlsRequest {}

/// The `mx.{domain}` certificate: 200 with PEM, or 404 when there's none (STARTTLS isn't offered).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MxTlsResponse {
    pub cert_chain_pem: String,
    /// Never logged.
    pub key_pem: String,
}

/// What a [`HDR_SIGNATURE`] covers. Every value is a single header line.
#[derive(Debug, Clone, Copy)]
pub struct SignedFields<'a> {
    pub id: &'a str,
    pub timestamp: u64,
    pub envelope_from: &'a str,
    pub recipient: &'a str,
    pub auth_results: &'a str,
    pub remote_ip: &'a str,
    /// SHA-256 of the body, lowercase hex.
    pub body_sha256: &'a str,
}

/// The string the signature covers: a version tag and the fields, one per line. `None` if any
/// field holds a CR or LF (it couldn't be a header, and could shift the fields).
pub fn canonical(f: &SignedFields<'_>) -> Option<String> {
    let ts = f.timestamp.to_string();
    let parts = [
        "jkbase-mail-v1",
        f.id,
        &ts,
        f.envelope_from,
        f.recipient,
        f.auth_results,
        f.remote_ip,
        f.body_sha256,
    ];
    if parts.iter().any(|p| p.contains(['\r', '\n'])) {
        return None;
    }
    Some(parts.join("\n"))
}

type HmacSha256 = Hmac<Sha256>;

/// `v1=<hex>`; `None` if a field can't be canonicalised.
pub fn sign(secret: &[u8], f: &SignedFields<'_>) -> Option<String> {
    let c = canonical(f)?;
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(c.as_bytes());
    Some(format!("v1={}", hex(&mac.finalize().into_bytes())))
}

/// The app's check: the signature matches (constant time), the body hash is the body's, and the
/// timestamp is at most [`MAX_SIGNATURE_AGE_SECS`] old (and not from the future beyond that).
pub fn verify(secret: &[u8], f: &SignedFields<'_>, body: &[u8], header: &str, now: u64) -> bool {
    if now.abs_diff(f.timestamp) > MAX_SIGNATURE_AGE_SECS || sha256_hex(body) != f.body_sha256 {
        return false;
    }
    let (Some(c), Some(given)) = (canonical(f), header.strip_prefix("v1=")) else {
        return false;
    };
    let Some(given) = unhex(given) else {
        return false;
    };
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(c.as_bytes());
    mac.verify_slice(&given).is_ok()
}

pub fn sha256_hex(body: &[u8]) -> String {
    hex(&Sha256::digest(body))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields<'a>(sha: &'a str, ts: u64) -> SignedFields<'a> {
        SignedFields {
            id: "in_1",
            timestamp: ts,
            envelope_from: "a@b.example",
            recipient: "support@acme.example",
            auth_results: "mx.jkbase.app; spf=pass smtp.mailfrom=b.example",
            remote_ip: "192.0.2.1",
            body_sha256: sha,
        }
    }

    #[test]
    fn sign_verify_and_tamper() {
        let body = b"Subject: hi\r\n\r\nhello\r\n";
        let sha = sha256_hex(body);
        let f = fields(&sha, 1_000);
        let sig = sign(b"k", &f).unwrap();
        assert!(verify(b"k", &f, body, &sig, 1_100));
        assert!(!verify(b"other", &f, body, &sig, 1_100), "wrong key");
        assert!(!verify(b"k", &f, b"tampered", &sig, 1_100), "body changed");
        assert!(
            !verify(b"k", &f, body, &sig, 1_000 + MAX_SIGNATURE_AGE_SECS + 1),
            "stale"
        );
        let mut g = f;
        g.recipient = "other@acme.example";
        assert!(!verify(b"k", &g, body, &sig, 1_100), "header changed");
        let mut g = f;
        g.auth_results = "mx.jkbase.app; dkim=pass";
        assert!(!verify(b"k", &g, body, &sig, 1_100), "auth results changed");
        assert!(!verify(b"k", &f, body, "v1=zz", 1_100));
        assert!(!verify(b"k", &f, body, &sig.replace("v1=", "v2="), 1_100));
    }

    #[test]
    fn newlines_cant_shift_fields() {
        let sha = sha256_hex(b"");
        let mut f = fields(&sha, 1);
        f.envelope_from = "a@b\nsupport@acme.example";
        assert!(canonical(&f).is_none());
        assert!(sign(b"k", &f).is_none());
    }

    #[test]
    fn wire_shapes() {
        let r = RcptResponse::Reject {
            reason: RcptReject::UnknownDomain,
        };
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["result"], "reject");
        assert_eq!(j["reason"], "unknown_domain");
        let d = serde_json::to_value(DeliverResponse::Retry { reason: "x".into() }).unwrap();
        assert_eq!(d["outcome"], "retry");
    }
}

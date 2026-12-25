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
//! is rejected. Header values are printable ASCII only: anything else in an address or the auth
//! results (SMTPUTF8 mail) is sent as [`header_value`] percent-encodes it, and the signature
//! covers the values exactly as sent, so the app checks them before decoding
//! ([`decode_header_value`]). Raw UTF-8 in a header reads differently in every HTTP stack.

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const PATH_INBOUND_RCPT: &str = "/v1/inbound/rcpt";
pub const PATH_INBOUND_ACCEPTED: &str = "/v1/inbound/accepted";
/// End of DATA, before `250`: hold each recipient's place in its project's daily cap
/// ([`InboundReserveRequest`]). RCPT only reads the count; this is where it rises.
pub const PATH_INBOUND_RESERVE: &str = "/v1/inbound/reserve";
/// A reserved message was never spooled: give its places back ([`InboundReleaseRequest`]).
pub const PATH_INBOUND_RELEASE: &str = "/v1/inbound/release";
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
        /// The project's owner: the edge's delivery-fairness key (one tenant's apps can't take
        /// another's delivery slots), never an authority. `""` from an older server.
        #[serde(default)]
        tenant: String,
    },
    /// `550`: never accepted (unknown domain, local part not in the rules, inbound off).
    Reject { reason: RcptReject },
    /// `452`: try later (daily cap, project can't run now).
    Defer { reason: RcptDefer },
    /// jkbase's own address under `unsub.{suffix}` (§4(l)): accept, for no project. The message
    /// is never spooled, authenticated or delivered; only `action` happens, before the `250`.
    Platform {
        action: PlatformRcpt,
        /// Largest message taken ([`MAX_PLATFORM_MESSAGE_BYTES`]).
        max_size: u64,
    },
    /// Accept for a managed mailbox (docs/managed-mailboxes-design.md §5.2). An edge that doesn't
    /// know this answer can't read it and says `451`, so it never takes mail it would later drop.
    Mailbox {
        project_id: String,
        /// The project's owner, as in `Accept`.
        tenant: String,
        /// Goes with the copy, unchanged, into every later request ([`MailboxTarget`]).
        mailbox: MailboxTarget,
        /// The mailbox's main address, whichever of its addresses was asked for.
        address: String,
        /// Larger never fits: `552`.
        max_size: u64,
        /// Larger doesn't fit now: `452`, never a refusal for good.
        room: u64,
        /// The project's spool ceiling, as in `Accept`.
        queued_bytes_max: u64,
        /// The most of it this one mailbox may fill, copies set aside included.
        mailbox_queued_bytes_max: u64,
    },
}

/// The mailbox a copy was accepted for, by ids the host made up and never uses twice: whatever
/// becomes of the address, the domain or the project's name, the copy is this mailbox's.
///
/// Requests refuse fields they don't know, so where one has a target it is left out for app mail:
/// an older server reads that as before.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailboxTarget {
    /// The project's set of mailboxes, `mbx-…`.
    pub mbx_id: String,
    /// `mb-…`
    pub mailbox_id: String,
}

/// What a message to one of jkbase's own addresses does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlatformRcpt {
    /// `u-{token}@`: record the unsubscribe ([`crate::mail_marketing::PATH_UNSUB_MAILTO`]) with
    /// this token, which the server verified at RCPT. The edge parses nothing out of the address.
    Unsubscribe { token: String },
    /// `confirm@`: auto-replies and bounces to jkbase's confirmations. Taken and discarded unread.
    Discard,
}

/// A mailto unsubscribe is a few lines; nothing to jkbase's own addresses needs more.
pub const MAX_PLATFORM_MESSAGE_BYTES: u64 = 64 * 1024;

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
    /// No room in the mailbox: `452 4.2.2`. Only said of mailboxes, as is the next.
    MailboxFull,
    /// The mailbox can't take mail now: `451 4.3.0`.
    MailboxUnavailable,
}

/// One accepted recipient of a spooled message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedRecipient {
    pub project_id: String,
    pub recipient: String,
    /// Set for a mailbox's mail. A message is for mailboxes or for apps, never for both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailbox: Option<MailboxTarget>,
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

/// Reserve a message's recipients before `250`. Every recipient is decided again as at RCPT, in
/// the transaction that counts it, so parallel sessions can't overshoot the daily cap.
/// Idempotent per `(in_id, project, recipient)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboundReserveRequest {
    pub in_id: String,
    pub recipients: Vec<AcceptedRecipient>,
    /// Bytes as they will be spooled. Needed for mailboxes, whose room is reserved too; left out
    /// for app mail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum InboundReserveResponse {
    /// Every recipient holds a place; spool, then `250`.
    Reserved,
    /// Nothing reserved; `452`/`451`. A recipient taken at RCPT and no longer (rules, binding,
    /// block) is `Unavailable`: the sender retries and RCPT then says why.
    Defer { reason: RcptDefer },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboundReleaseRequest {
    pub in_id: String,
    /// The mailboxes it was reserved for; left out for app mail.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mailboxes: Vec<MailboxTarget>,
}

/// Longest envelope sender kept (RFC 5321 §4.5.3.1.3's reverse-path, brackets aside).
pub const MAX_ENVELOPE_FROM: usize = 256;

/// An envelope sender the ledger and the app's `Jkbase-Mail-From` take: `""` (the null
/// reverse-path) or an address with an `@`, at most [`MAX_ENVELOPE_FROM`] bytes, no control
/// characters and no angle brackets. The edge refuses anything else at DATA; the server refuses a
/// report naming it.
pub fn valid_envelope_from(from: &str) -> bool {
    from.is_empty()
        || (from.len() <= MAX_ENVELOPE_FROM
            && from.contains('@')
            && !from.chars().any(|c| c.is_control() || c == '<' || c == '>'))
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
    /// Set for a mailbox's copy, which goes by it alone and not by `recipient`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailbox: Option<MailboxTarget>,
    /// The edge has lost the message of this mailbox's copy for good and sends none. If the copy is
    /// still to be delivered, the server records its loss and answers [`DeliverResponse::Lost`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub body_lost: bool,
}

fn is_false(b: &bool) -> bool {
    !b
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DeliverResponse {
    /// The app answered 2xx: delete this copy.
    Delivered,
    /// Try again later (5xx, 408, 429, timeout, the app couldn't be woken).
    Retry { reason: String },
    /// Never deliverable (another 4xx, inbound turned off, the domain changed hands): delete it.
    /// No bounce is sent (we accepted it; P0-MAIL-3). Never said of a mailbox's copy.
    Failed { reason: String },
    /// A mailbox's copy its owner had deleted: delete it. Only this, `Delivered`, `Purged` and `Lost`
    /// let the edge drop a mailbox's copy; after anything else, an HTTP status included, it keeps it.
    Deleted,
    /// The mailbox, or its whole project, is gone for good: delete the copy.
    Purged,
    /// It is on record that this copy's message was lost ([`DeliverMeta::body_lost`]): delete what is
    /// left of the copy. To an edge that still has the message this is no reason to drop it.
    Lost,
    /// Kept, but out of the queue and the project's spool ceiling until somebody asks for it: try
    /// seldom.
    SetAside,
    /// The server knows nothing of this mailbox's copy, which can't be right: keep it, and alert.
    Hold { reason: String },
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

/// A header value for `s`: printable ASCII (inner spaces included) as is, `%`, a leading or
/// trailing space and every other byte of its UTF-8 as `%XX`. Plain addresses come out unchanged.
pub fn header_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let last = s.len().saturating_sub(1);
    for (i, &b) in s.as_bytes().iter().enumerate() {
        // An edge space too: HTTP stacks trim a header value, which would break the signature.
        let edge_space = b == b' ' && (i == 0 || i == last);
        if (0x20..0x7f).contains(&b) && b != b'%' && !edge_space {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The value [`header_value`] encoded; `None` if it isn't one (a stray `%`, bad UTF-8).
pub fn decode_header_value(v: &str) -> Option<String> {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The string the signature covers: a version tag and the fields, one per line. `None` unless
/// every field is printable ASCII (a header value as [`header_value`] makes it): a CR or LF
/// could shift the fields, and other bytes can't be a header the app reads as we signed it.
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
    if parts
        .iter()
        .any(|p| !p.bytes().all(|b| (0x20..0x7f).contains(&b)))
    {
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

    /// App mail's requests are, byte for byte, what an older server takes, which refuses fields it
    /// doesn't know; and an older edge's are read here.
    #[test]
    fn app_mail_looks_the_same_on_the_wire() {
        fn same<T: Serialize + serde::de::DeserializeOwned>(old: &str) -> T {
            let v: T = serde_json::from_str(old).unwrap();
            assert_eq!(serde_json::to_string(&v).unwrap(), old);
            v
        }
        let to = r#"{"project_id":"p","recipient":"a@b.test"}"#;
        let r: InboundReserveRequest = same(&format!(r#"{{"in_id":"in_1","recipients":[{to}]}}"#));
        assert_eq!((r.size, &r.recipients[0].mailbox), (None, &None));
        same::<AcceptedReport>(&format!(
            r#"{{"in_id":"in_1","envelope_from":"","remote_ip":"192.0.2.1","size":1,"recipients":[{to}],"received_unix":2}}"#
        ));
        same::<InboundReleaseRequest>(r#"{"in_id":"in_1"}"#);
        same::<DeliverMeta>(
            r#"{"in_id":"in_1","project_id":"p","recipient":"a@b.test","envelope_from":"","auth_results":"x","remote_ip":"192.0.2.1","body_sha256":"00"}"#,
        );
        same::<RcptResponse>(
            r#"{"result":"accept","project_id":"p","domain":"b.test","max_size":1,"queued_bytes_max":2,"tenant":"t"}"#,
        );
    }

    /// What an edge or server without mailboxes makes of the new words: nothing it could act on.
    #[test]
    fn an_older_build_cannot_misread_a_mailboxs() {
        #[derive(Debug, Deserialize)]
        #[serde(tag = "result", rename_all = "snake_case")]
        #[allow(dead_code)]
        enum OldRcpt {
            Accept { project_id: String },
            Reject { reason: String },
        }
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct OldRecipient {
            project_id: String,
            recipient: String,
        }
        let mailbox = MailboxTarget {
            mbx_id: "mbx-1".into(),
            mailbox_id: "mb-1".into(),
        };
        let take = RcptResponse::Mailbox {
            project_id: "p".into(),
            tenant: "t".into(),
            mailbox: mailbox.clone(),
            address: "a@b.test".into(),
            max_size: 1,
            room: 2,
            queued_bytes_max: 4,
            mailbox_queued_bytes_max: 1,
        };
        let text = serde_json::to_string(&take).unwrap();
        assert!(serde_json::from_str::<OldRcpt>(&text).is_err(), "{text}");
        assert_eq!(serde_json::from_str::<RcptResponse>(&text).unwrap(), take);
        let to = AcceptedRecipient {
            project_id: "p".into(),
            recipient: "a@b.test".into(),
            mailbox: Some(mailbox),
        };
        let text = serde_json::to_string(&to).unwrap();
        assert!(
            serde_json::from_str::<OldRecipient>(&text).is_err(),
            "{text}"
        );
        assert_eq!(
            serde_json::from_str::<AcceptedRecipient>(&text).unwrap(),
            to
        );
    }

    #[test]
    fn envelope_senders_the_ledger_takes() {
        for ok in ["", "a@b.test", "\"a b\"@b.test", "ü@bücher.test"] {
            assert!(valid_envelope_from(ok), "{ok:?}");
        }
        let long = format!("{}@b.test", "a".repeat(MAX_ENVELOPE_FROM));
        let bad = [
            "nobody",
            "a@b.test\r\nX: y",
            "a\0@b.test",
            "<a@b.test>",
            "a@b\u{85}.test",
        ];
        for bad in bad.iter().copied().chain([long.as_str()]) {
            assert!(!valid_envelope_from(bad), "{bad:?}");
        }
    }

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
    fn header_values_are_printable_ascii_and_round_trip() {
        for s in [
            "support@acme.example",
            "ünï@exämple.de",
            "a%b@x",
            "a\x7f@x",
            "q\"x y\"@x",
        ] {
            let v = header_value(s);
            assert!(v.bytes().all(|b| (0x20..0x7f).contains(&b)), "{v}");
            assert_eq!(decode_header_value(&v).as_deref(), Some(s));
        }
        assert_eq!(header_value("support@acme.example"), "support@acme.example");
        assert_eq!(header_value("ü@x"), "%C3%BC@x");
        assert_eq!(header_value(" a b "), "%20a b%20");
        assert_eq!(decode_header_value("%20a b%20").as_deref(), Some(" a b "));
        assert_eq!(decode_header_value("%zz"), None);
        assert_eq!(decode_header_value("%C3"), None, "not UTF-8");
        let f = |from| SignedFields {
            id: "in_00",
            timestamp: 1,
            envelope_from: from,
            recipient: "a@x",
            auth_results: "mx; none",
            remote_ip: "192.0.2.1",
            body_sha256: "00",
        };
        assert!(canonical(&f("ü@x")).is_none(), "raw UTF-8 is never signed");
        assert!(canonical(&f("a\x7f@x")).is_none());
        assert!(canonical(&f(&header_value("ü@x"))).is_some());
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
        let p = RcptResponse::Platform {
            action: PlatformRcpt::Unsubscribe { token: "t".into() },
            max_size: MAX_PLATFORM_MESSAGE_BYTES,
        };
        let j = serde_json::to_value(&p).unwrap();
        assert_eq!(
            (&j["result"], &j["action"]["kind"]),
            (&"platform".into(), &"unsubscribe".into())
        );
        assert_eq!(serde_json::from_value::<RcptResponse>(j).unwrap(), p);
        let d = serde_json::to_value(DeliverResponse::Retry { reason: "x".into() }).unwrap();
        assert_eq!(d["outcome"], "retry");
    }
}

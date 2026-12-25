//! The marketing half of the mail-edge protocol (M2b, docs/managed-mail-design.md §4(l)): the
//! one-click unsubscribe, the Undo nonce, the recipient-started re-subscribe and jkbase's own
//! confirmation mail. Same transport and status semantics as [`crate::mail_edge`] (200 done, 409
//! final, 400 malformed, 5xx retry); a separate module so the inbound work can extend that one
//! without touching this.
//!
//! The edge serves the public pages on `mail.{domain}` and renders every word of them; the server
//! decides everything. Nothing the tenant controls reaches a page except the list name (shape-
//! checked, [`valid_list`]) and the verified From domain.

use serde::{Deserialize, Serialize};

/// What a token from an unsubscribe link or mailto names: its list and sender (for the GET page).
pub const PATH_UNSUB_LOOKUP: &str = "/v1/unsub/lookup";
/// Record an unsubscribe (HTTPS POST or one-click).
pub const PATH_UNSUB: &str = "/v1/unsub";
/// Revert the record one HTTPS POST created, with the nonce only that response held.
pub const PATH_UNSUB_UNDO: &str = "/v1/unsub/undo";
/// Record an unsubscribe that arrived by mail at `u-{token}@unsub.{suffix}` (the inbound MX's
/// RCPT stage classifies with [`classify_unsub_rcpt`], then calls this once per message).
pub const PATH_UNSUB_MAILTO: &str = "/v1/unsub/mailto";
/// Queue a re-subscribe request from the `/r/{project}` form. Always 200: what happens to it is
/// decided later and is never told to the requester.
pub const PATH_RESUB_REQUEST: &str = "/v1/resub/request";
/// What a confirmation link may lift (the GET page; changes nothing).
pub const PATH_CONFIRM_VIEW: &str = "/v1/confirm/view";
/// Lift the ticked scopes and spend the link.
pub const PATH_CONFIRM_APPLY: &str = "/v1/confirm/apply";
/// The edge's confirmation worker takes the confirmations due now.
pub const PATH_CONFIRM_LEASE: &str = "/v1/confirm/lease";
pub const PATH_CONFIRM_SUBMITTED: &str = "/v1/confirm/submitted";
pub const PATH_CONFIRM_FAILED: &str = "/v1/confirm/failed";

/// Longest list id. jkbase shows it on its own pages, so its shape is fixed: `[a-z0-9-]{1,32}`.
pub const MAX_LIST_LEN: usize = 32;
/// An unsubscribe token: 128-bit row id + 64-bit MAC, lowercase base32 unpadded.
pub const UNSUB_TOKEN_LEN: usize = 39;
/// A confirmation-link token: 128 random bits, lowercase base32 unpadded.
pub const CONFIRM_TOKEN_LEN: usize = 26;
/// The mailto local-part prefix: `u-{token}@unsub.{suffix}`.
pub const MAILTO_PREFIX: &str = "u-";
/// The local part jkbase's confirmations come from (and whose replies it discards).
pub const CONFIRM_LOCAL: &str = "confirm";

/// Whether `s` is a well-formed list id.
pub fn valid_list(s: &str) -> bool {
    (1..=MAX_LIST_LEN).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

const B32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// RFC 4648 base32, lowercase, no padding.
pub fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &b in bytes {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(B32[((acc >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(B32[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// Inverse of [`base32_encode`]. `None` for any other character, or for trailing bits that
/// aren't zero (so each byte string has exactly one spelling).
pub fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 5 / 8);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = B32.iter().position(|&x| x == c)? as u32;
        acc = (acc << 5) | v;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
        acc &= (1 << bits) - 1;
    }
    (acc == 0).then_some(out)
}

/// Shape check only (the MAC is the server's): 39 lowercase base32 characters.
pub fn plausible_unsub_token(s: &str) -> bool {
    s.len() == UNSUB_TOKEN_LEN && base32_decode(s).is_some_and(|b| b.len() == 24)
}

pub fn plausible_confirm_token(s: &str) -> bool {
    s.len() == CONFIRM_TOKEN_LEN && base32_decode(s).is_some_and(|b| b.len() == 16)
}

/// What the inbound MX does with a recipient under `unsub.{suffix}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsubRcpt {
    /// `u-{token}@unsub.{suffix}`: accept, then [`PATH_UNSUB_MAILTO`] with the token. Never
    /// replied to or bounced (P0-MAIL-3).
    Token(String),
    /// `confirm@` and `notices@unsub.{suffix}`: auto-replies and bounces to jkbase's own mail. Accept and
    /// discard, unread.
    Discard,
    /// Any other local part there: refuse at RCPT.
    Reject,
    /// Not jkbase's unsubscribe domain.
    NotOurs,
}

/// Classify an envelope recipient for the inbound MX. `mail_suffix` is `m.{domain}`.
pub fn classify_unsub_rcpt(rcpt: &str, mail_suffix: &str) -> UnsubRcpt {
    let Some((local, domain)) = rcpt.trim().rsplit_once('@') else {
        return UnsubRcpt::NotOurs;
    };
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    if domain != format!("unsub.{}", mail_suffix.to_ascii_lowercase()) {
        return UnsubRcpt::NotOurs;
    }
    let local = local.to_ascii_lowercase();
    if local == CONFIRM_LOCAL || local == crate::mail_notice::NOTICE_LOCAL {
        return UnsubRcpt::Discard;
    }
    match local.strip_prefix(MAILTO_PREFIX) {
        Some(t) if plausible_unsub_token(t) => UnsubRcpt::Token(t.to_string()),
        _ => UnsubRcpt::Reject,
    }
}

/// The two headers jkbase puts on every marketing message (P0-MAIL-11), replacing the tenant's.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnsubHeaders {
    /// `List-Unsubscribe` value: `<https://…/u/{token}>, <mailto:u-{token}@unsub.…>`.
    pub list_unsubscribe: String,
    /// `List-Unsubscribe-Post` value: `List-Unsubscribe=One-Click`.
    pub list_unsubscribe_post: String,
}

/// What an unsubscribe applies to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Everything this project sends on the marketing stream, lists that don't exist yet too.
    All,
    List(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRequest {
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum LookupResponse {
    Found { list: String, sender_domain: String },
    /// Malformed, forged, or the project is gone: the page says the link isn't valid.
    Unknown,
}

/// Which way the unsubscribe arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsubVia {
    Https,
    Mailto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnsubRequest {
    pub token: String,
    /// `List` here means the token's own list; any list name in it is ignored.
    pub all: bool,
    pub via: UnsubVia,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum UnsubResponse {
    Done {
        /// A record was created (it wasn't already unsubscribed from that scope).
        changed: bool,
        /// Only when `changed` and via HTTPS: the Undo nonce, held only by this response.
        undo: Option<String>,
        list: String,
        sender_domain: String,
    },
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoRequest {
    pub token: String,
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoResponse {
    pub undone: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResubRequest {
    pub project_id: String,
    pub address: String,
}

/// One box on the confirmation page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeOption {
    pub scope: Scope,
    /// For a list under "all": it isn't unsubscribed itself, only blocked by "all", and ticking
    /// it adds an exception.
    pub exception: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ConfirmView {
    Valid {
        sender_domain: String,
        options: Vec<ScopeOption>,
    },
    /// Unknown, used or expired.
    Invalid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmApplyRequest {
    pub token: String,
    pub lift: Vec<Scope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ConfirmApplied {
    Applied { lifted: Vec<Scope> },
    Invalid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmLeaseRequest {
    pub max: u32,
}

/// One confirmation for the edge to build and send. The text is the edge's fixed template; only
/// these fields vary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmItem {
    pub conf_id: String,
    pub to: String,
    /// `confirm@unsub.{suffix}`: header From and (through the identity's MAIL FROM) envelope.
    pub from: String,
    /// The project's verified From domain, the only name the text carries.
    pub sender_domain: String,
    /// `https://mail.{domain}/c/{token}`.
    pub link: String,
    /// The project's own marketing tenant (`prj-<mail-id>-mk`).
    pub provider_tenant: String,
    pub configuration_set: String,
    /// When the lease ends (unix seconds). The edge doesn't hand the message to the provider
    /// after this, since the server may lease it again then; `None` from an older server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_until: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ConfirmLease {
    pub items: Vec<ConfirmItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmSubmitted {
    pub conf_id: String,
    pub provider_message_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmFailed {
    pub conf_id: String,
    /// The provider refused it for good (the request is dropped); otherwise it goes back to the
    /// head of the queue.
    pub permanent: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_round_trips_and_is_canonical() {
        for n in 0..40 {
            let b: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            let s = base32_encode(&b);
            assert_eq!(base32_decode(&s).unwrap(), b);
        }
        assert_eq!(base32_encode(&[0u8; 24]).len(), UNSUB_TOKEN_LEN);
        assert_eq!(base32_encode(&[0u8; 16]).len(), CONFIRM_TOKEN_LEN);
        assert_eq!(base32_encode(b"foobar"), "mzxw6ytboi");
        assert!(base32_decode("mzxw6ytboj").is_none(), "non-zero trailing bits");
        assert!(base32_decode("MZXW6YTBOI").is_none(), "uppercase is another spelling");
        assert!(base32_decode("mzxw6ytbo1").is_none());
    }

    #[test]
    fn list_shape() {
        assert!(valid_list("weekly"));
        assert!(valid_list("a-1"));
        assert!(valid_list(&"a".repeat(32)));
        for bad in ["", "Weekly", "a_b", "a b", "ü", "<b>", &"a".repeat(33)] {
            assert!(!valid_list(bad), "{bad:?}");
        }
    }

    #[test]
    fn mailto_classification() {
        let t = base32_encode(&[7u8; 24]);
        let s = "m.jkbase.app";
        assert_eq!(
            classify_unsub_rcpt(&format!("u-{t}@unsub.m.jkbase.app"), s),
            UnsubRcpt::Token(t.clone())
        );
        assert_eq!(
            classify_unsub_rcpt(&format!("U-{}@UNSUB.M.JKBASE.APP.", t.to_uppercase()), s),
            UnsubRcpt::Token(t.clone())
        );
        assert_eq!(classify_unsub_rcpt("confirm@unsub.m.jkbase.app", s), UnsubRcpt::Discard);
        assert_eq!(classify_unsub_rcpt("u-short@unsub.m.jkbase.app", s), UnsubRcpt::Reject);
        assert_eq!(classify_unsub_rcpt("postmaster@unsub.m.jkbase.app", s), UnsubRcpt::Reject);
        assert_eq!(
            classify_unsub_rcpt(&format!("u-{t}@evil.unsub.m.jkbase.app"), s),
            UnsubRcpt::NotOurs
        );
        assert_eq!(classify_unsub_rcpt("a@example.com", s), UnsubRcpt::NotOurs);
        assert_eq!(classify_unsub_rcpt("nope", s), UnsubRcpt::NotOurs);
    }

    #[test]
    fn scope_wire_shape() {
        assert_eq!(serde_json::to_value(Scope::All).unwrap(), "all");
        assert_eq!(
            serde_json::to_value(Scope::List("weekly".into())).unwrap(),
            serde_json::json!({"list": "weekly"})
        );
    }
}

//! The local-socket protocol between `jkbase-mail` (the sandboxed mail edge) and `jkbase-server`
//! (trusted control), docs/managed-mail-design.md §3 and D4. One definition used by both ends, so
//! they can't drift on a security seam.
//!
//! The edge holds no store, no DKIM key and no DNS credential. For every send it asks the server
//! to **authorize** (the policy gate, §4(d): approval, pause, From alignment, recipients,
//! suppression, size, caps — then a reservation), and it reports back what the provider did with
//! the message (**submitted** / **failed**) and every verified provider **event** (§4(e)). The
//! server attributes an event to a project only through the provider message id recorded at
//! `submitted` (P0-MAIL-9), never through anything inside the event.
//!
//! Transport: HTTP/1.1 + JSON over a Unix socket that only the edge's uid may connect to (the
//! server checks `SO_PEERCRED`). Paths are [`PATH_AUTHORIZE`] &c.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The cheap bearer check the edge makes before it reads a send's body ([`KeyRequest`]).
pub const PATH_KEY: &str = "/v1/key";
pub const PATH_AUTHORIZE: &str = "/v1/authorize";
pub const PATH_RELEASE: &str = "/v1/release";
pub const PATH_SUBMITTED: &str = "/v1/submitted";
pub const PATH_FAILED: &str = "/v1/failed";
pub const PATH_EVENT: &str = "/v1/event";
/// Asked by the delivery worker before each submission attempt, so a pause (admin, gate or global)
/// stops mail already in the spool, not only new sends.
pub const PATH_CHECK: &str = "/v1/check";
/// Asked at each `RCPT` of a letter ([`LetterRecipientRequest`]).
pub const PATH_LETTER_RECIPIENT: &str = "/v1/letter-recipient";
/// Asked by the event poller when several projects' events fail at once, to tell an outage of
/// ours (hold everything) from those projects' events failing (keep receiving everyone else's).
/// 200 when the server's store takes a write.
pub const PATH_HEALTH: &str = "/v1/health";

/// [`PATH_HEALTH`]'s request: nothing to say.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthRequest {}

/// Envelope recipients per message (§4(d) step 3; also SES's `Destination` limit).
pub const MAX_RECIPIENTS: usize = 50;
/// Outbound message size cap (D9), checked on the final normalised bytes.
pub const MAX_MESSAGE_BYTES: u64 = 10 * 1024 * 1024;
/// The same on the `personal` stream: people attach photos.
pub const MAX_PERSONAL_MESSAGE_BYTES: u64 = 25 * 1024 * 1024;

/// A send stream (§4(l)). Each is its own provider tenant and its own reputation gate, so a
/// newsletter's complaints can't pause password resets (P0-MAIL-6). A `Marketing` send names a
/// list, has one recipient, and carries jkbase's one-click unsubscribe (P0-MAIL-11).
///
/// `Personal` is mail people write from their mailboxes (docs/managed-mailboxes-design.md §6). It
/// comes from **who** sends, a project's mail VM, and never from anything a sender says:
/// [`Self::parse`] doesn't know it.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum Stream {
    #[default]
    Transactional,
    Marketing,
    Personal,
}

impl Stream {
    pub const ALL: [Stream; 3] = [Stream::Transactional, Stream::Marketing, Stream::Personal];

    pub fn as_str(self) -> &'static str {
        match self {
            Stream::Transactional => "transactional",
            Stream::Marketing => "marketing",
            Stream::Personal => "personal",
        }
    }

    /// Suffix of the provider tenant/configuration-set name (`prj-<mail-id>-tx` / `-mk` / `-ps`).
    pub fn suffix(self) -> &'static str {
        match self {
            Stream::Transactional => "tx",
            Stream::Marketing => "mk",
            Stream::Personal => "ps",
        }
    }

    /// A stream a sender may ask for by name: an app's two, never `personal`.
    pub fn parse(s: &str) -> Option<Stream> {
        match s {
            "transactional" => Some(Stream::Transactional),
            "marketing" => Some(Stream::Marketing),
            _ => None,
        }
    }
}

/// Whose is this `jkmk_` key, and can it send now? Asked before the edge reads a single body
/// byte, so a made-up key, or one of a project that isn't approved, is paused or is blocked for
/// bandwidth, costs one store read and never a body; the bytes a sendable key's body holds are
/// charged to its tenant. Only admission: [`AuthorizeRequest`] stays the gate, so a key revoked
/// mid-upload is still refused.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyRequest {
    /// Never logged on either side.
    pub key_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum KeyResponse {
    /// A live key, bound to its project's current owner, whose project can send now.
    Known {
        tenant_id: String,
        project_id: String,
    },
    /// Unknown, revoked or orphaned; or its project can't send now (not approved, paused,
    /// bandwidth-blocked).
    Unknown,
}

/// Ask the server whether a message may be sent, and reserve it against the caps if so.
///
/// Every address here was parsed by the edge's strict parser (one From mailbox, no group syntax,
/// no comments); the server re-validates the shapes it relies on rather than trusting the edge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizeRequest {
    /// The presented `jkmk_` secret. The server resolves it with `lookup_mail_key_by_secret` and
    /// re-binds it to the project's current owner. Never logged on either side. Required on an
    /// API send; on a gateway submission it's the optional `AUTH PLAIN` key, which must then
    /// belong to the project the [`Self::gateway_ticket`] names (D5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_secret: Option<String>,
    /// A gateway submission (M3): the ticket the server minted for the attested submission socket
    /// (`crate::mail_attest`), single-use. The server takes the VM's address from its own ticket
    /// book and resolves the project again; no address the edge reports is ever read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_ticket: Option<String>,
    pub stream: Stream,
    /// The single header From addr-spec (`local@domain`).
    pub from: String,
    /// The `Sender` addr-spec, if the message has one.
    #[serde(default)]
    pub sender: Option<String>,
    /// The envelope sender, from a mail VM only: there it must be the header `From` too. An app's
    /// is never used (the bounce domain is forced), so it isn't sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_from: Option<String>,
    /// Envelope recipients (addr-specs), already deduplicated case-insensitively.
    pub recipients: Vec<String>,
    /// Size of the normalised message the edge will spool, plus [`UNSUB_HEADER_ROOM`] on a
    /// marketing send (the headers the edge injects after the gate).
    pub size: u64,
    /// The list a marketing send is for (`[a-z0-9-]{1,32}`, required there; refused on
    /// transactional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list: Option<String>,
    /// SHA-256 (first 16 bytes, hex) of the message body, on transactional sends: the gate flags
    /// the same body to more than 50 recipients a day there (newsletters belong on marketing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_hash: Option<String>,
}

/// Bytes the edge may add to a marketing message after the gate: the two unsubscribe header
/// fields, folded, are under 300.
pub const UNSUB_HEADER_ROOM: u64 = 512;

/// What the edge needs to spool and submit an authorized message. Everything the provider is told
/// about tenancy comes from here, never from the message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Authorization {
    /// Server-minted id for this reservation; every later report names it.
    pub send_id: String,
    /// Who the send is charged to, as the gate resolved it (a gateway submission's edge checks
    /// it is the session's sender).
    pub tenant_id: String,
    pub project_id: String,
    /// Provider tenant and configuration-set name (`prj-<mail-id>-tx`).
    pub provider_tenant: String,
    pub configuration_set: String,
    /// The project's per-project spool ceiling (bytes queued in the edge, `mail_queued_bytes`).
    pub queued_bytes_max: u64,
    /// On a marketing send: the headers the edge must put on the message, replacing any
    /// `List-Unsubscribe`/`List-Unsubscribe-Post` the tenant set (P0-MAIL-11).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsubscribe: Option<crate::mail_marketing::UnsubHeaders>,
}

/// A refusal from the policy gate. `code` is stable and machine-readable; `message` is safe to show
/// the tenant (it never names another project's data).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Refusal {
    pub code: RefusalCode,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    /// Unknown, revoked or orphaned mail key.
    Unauthorized,
    /// The project isn't approved for outbound (D11).
    NotApproved,
    /// The stream, the project or all outbound is paused.
    Paused,
    /// The From/Sender isn't in one of the project's verified mail domains (P0-MAIL-2).
    FromNotAllowed,
    /// A recipient is on the project's suppression list.
    Suppressed,
    /// Too many recipients, no recipients, or a malformed address.
    BadRecipients,
    TooLarge,
    /// A rate or daily cap has no room.
    RateLimited,
    /// The stream isn't one this request can use: `personal`, which only a mail VM sends on.
    StreamUnavailable,
    /// A marketing send to an address that unsubscribed from its list, or from all of the
    /// project's marketing.
    Unsubscribed,
    /// A marketing send without a valid list id, or a transactional one with a list.
    BadList,
}

impl RefusalCode {
    /// The HTTP status the send API answers with.
    pub fn http_status(self) -> u16 {
        match self {
            RefusalCode::Unauthorized => 401,
            RefusalCode::NotApproved | RefusalCode::Paused | RefusalCode::FromNotAllowed => 403,
            RefusalCode::Suppressed
            | RefusalCode::BadRecipients
            | RefusalCode::StreamUnavailable
            | RefusalCode::Unsubscribed
            | RefusalCode::BadList => 422,
            RefusalCode::TooLarge => 413,
            RefusalCode::RateLimited => 429,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum AuthorizeResponse {
    Authorized(Authorization),
    Refused(Refusal),
}

/// May a letter go to this one address? The gate refuses a letter whole, so whoever it can never
/// go to is told apart at `RCPT`, and everybody else still gets it. Reserves nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LetterRecipientRequest {
    /// As [`AuthorizeRequest::gateway_ticket`]: only this says whose letter it is.
    pub gateway_ticket: String,
    pub recipient: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum LetterRecipientResponse {
    Accepted,
    /// Not this one, for the reason in `message`, which the letter's writer may read.
    Refused {
        message: String,
    },
    /// The ticket names no mail VM of a project (any more): no answer about the address.
    Unknown,
}

/// The edge couldn't spool an authorized message (disk, spool ceiling): give the reservation back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseRequest {
    pub send_id: String,
}

/// Before each copy: may this spooled send go now, and to whom is it still to go?
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckRequest {
    pub send_id: String,
    /// The provider just refused a copy: is that final (`Proceed`), or may it pass (`Hold`)? An
    /// older server doesn't see the question, and answers whether the send may go.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
}

/// The server's answer to [`CheckRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum CheckResponse {
    /// Submit the next copy now, to one of these recipients (canonical, never empty): the send's
    /// own, minus those already settled and any suppressed since it was authorized.
    Proceed { recipients: Vec<String> },
    /// Paused, or not ready to go: keep it spooled and ask again later (it still expires at the retry horizon).
    Hold { reason: String },
    /// Never send it (the project or its approval is gone, or the send was already settled):
    /// delete the body and report `failed`.
    Drop { reason: String },
}

/// The provider accepted one recipient's copy, or on `personal` one letter for all of
/// `recipients`. `provider_message_id` is what its events will name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmittedReport {
    pub send_id: String,
    pub recipient: String,
    pub provider_message_id: String,
    /// A letter's recipients, `recipient` (the first) included; empty for an app's copy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recipients: Vec<String>,
    /// The `Message-ID` a letter was written with, which the provider replaces
    /// ([`crate::mail_letter_ids`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// A copy will never be delivered: a permanent provider refusal, or the retry window ran out.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedReport {
    pub send_id: String,
    /// Whose copy; `None` for every copy still to be sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    /// Short, content-free reason (P0-MAIL-10): an error code, never message text.
    pub reason: String,
}

/// One provider event, already authenticated by the edge (topic, signature, cert URL, freshness).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderEvent {
    /// The notification's own id (SNS `MessageId`): the server's replay key, recorded only in the
    /// same transaction that applies the event, so a retry after a crash still lands.
    pub notification_id: String,
    pub provider_message_id: String,
    pub kind: ProviderEventKind,
    /// Event time (unix seconds) as the provider stated it.
    pub timestamp: u64,
    /// By recipient, as the provider spells them: what their server said when it sent the mail back
    /// ([`crate::mail_words`]), for a letter's failure notice. Nothing else reads it, and there may
    /// be none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub said: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProviderEventKind {
    Delivery {
        recipients: Vec<String>,
    },
    /// `permanent` = a hard bounce (suppress, counts toward the gate). Transient bounces are
    /// recorded only.
    Bounce {
        permanent: bool,
        recipients: Vec<String>,
    },
    Complaint {
        recipients: Vec<String>,
    },
    /// The provider refused the message after accepting it (e.g. a virus verdict).
    Reject,
    DeliveryDelay {
        recipients: Vec<String>,
    },
    /// The provider rendered it but the recipient's server never answered; recorded only.
    Other {
        name: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EventOutcome {
    Applied,
    /// The notification id was already applied.
    Duplicate,
    /// No send has this provider message id (a foreign or expired message): dropped.
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventResponse {
    pub outcome: EventOutcome,
}

/// The domain of an addr-spec (after the last `@`), lowercased. `None` if there is no `@`.
pub fn address_domain(addr: &str) -> Option<String> {
    let (_, d) = addr.rsplit_once('@')?;
    (!d.is_empty()).then(|| d.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_shapes_are_stable() {
        let r = AuthorizeResponse::Refused(Refusal {
            code: RefusalCode::FromNotAllowed,
            message: "x".into(),
        });
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["result"], "refused");
        assert_eq!(j["code"], "from_not_allowed");
        let e = ProviderEventKind::Bounce {
            permanent: true,
            recipients: vec!["a@b".into()],
        };
        assert_eq!(serde_json::to_value(&e).unwrap()["type"], "bounce");
        assert_eq!(
            serde_json::to_value(Stream::Transactional).unwrap(),
            "transactional"
        );
        assert_eq!(serde_json::to_value(Stream::Personal).unwrap(), "personal");
        let k = KeyResponse::Known {
            tenant_id: "t".into(),
            project_id: "p".into(),
        };
        assert_eq!(serde_json::to_value(&k).unwrap()["result"], "known");
        assert_eq!(
            serde_json::to_value(KeyResponse::Unknown).unwrap()["result"],
            "unknown"
        );
    }

    #[test]
    fn a_sender_cannot_name_the_personal_stream() {
        for s in Stream::ALL {
            let asked = Stream::parse(s.as_str());
            assert_eq!(asked, (s != Stream::Personal).then_some(s));
        }
    }

    #[test]
    fn address_helpers() {
        assert_eq!(
            address_domain("x@Mail.Acme.Example").as_deref(),
            Some("mail.acme.example")
        );
        assert_eq!(address_domain("x@"), None);
        assert_eq!(address_domain("nope"), None);
    }
}

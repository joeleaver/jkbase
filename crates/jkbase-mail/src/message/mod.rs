//! Message intake (§4(d)): JSON sends built with a real MIME builder ([`json`]), raw sends parsed
//! with one strict header parser and normalised ([`raw`]), before any policy runs.
//!
//! This is the P0-MAIL-2 seam. What leaves here is the *only* view of the message policy gets:
//! exactly one header From mailbox (and at most one Sender), envelope recipients passed explicitly
//! (never read back out of headers), no `Bcc`, and no `X-SES-*` header — SES acts on those, so a
//! tenant could otherwise name another project's tenant or configuration set.
//!
//! Every error string goes back to the tenant (and may be logged): it names the field or header
//! *name* at fault and never echoes a value or body (P0-MAIL-10).

mod address;
mod json;
mod raw;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_raw;
pub mod unsub;

use std::collections::{BTreeMap, HashSet};

use jkbase_common::mail_address::canonical_address;
use jkbase_common::mail_edge::{
    MAX_MESSAGE_BYTES, MAX_PERSONAL_MESSAGE_BYTES, MAX_RECIPIENTS, address_domain,
};

use address::{Names, is_dot_atom_text, parse_mailbox};
pub use raw::Directives;

/// A send as the tenant posted it to `/v1/send`. Unknown fields are refused, so a typo
/// (`"Bcc"` for `"bcc"`) is an error rather than a silently dropped recipient list.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendRequest {
    /// `"Acme <noreply@acme.example>"` or a bare addr-spec; required unless `raw`.
    pub from: Option<String>,
    /// Header To. For `raw`, the explicit envelope recipients (required).
    #[serde(default)]
    pub to: Vec<String>,
    #[serde(default)]
    pub cc: Vec<String>,
    /// Envelope only, never written into headers.
    #[serde(default)]
    pub bcc: Vec<String>,
    pub reply_to: Option<String>,
    pub subject: Option<String>,
    pub text: Option<String>,
    pub html: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Carried through; the caller validates it.
    pub stream: Option<String>,
    /// The marketing list (required on `stream: "marketing"`); carried through, the server
    /// validates it.
    pub list: Option<String>,
    /// Base64 RFC 5322 message. Exclusive with from/cc/bcc/reply_to/subject/text/html/headers.
    pub raw: Option<String>,
}

/// A normalised message plus the facts the policy gate decides on, all read by the strict
/// parsers here and nowhere else.
#[derive(Debug, Clone)]
pub struct Prepared {
    /// The normalised message (CRLF line endings in headers).
    pub bytes: Vec<u8>,
    /// The single header-From addr-spec.
    pub from: String,
    /// The Sender addr-spec, if the message has one.
    pub sender: Option<String>,
    /// Envelope recipients, deduplicated by [`canonical_address`] (first spelling kept), in order.
    pub recipients: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum MessageError {
    #[error("{0}")]
    Invalid(String),
    #[error("message larger than 10 MiB")]
    TooLarge,
}

fn invalid(msg: impl Into<String>) -> MessageError {
    MessageError::Invalid(msg.into())
}

/// Validate and normalise a send. `msg_id` is our id (dot-atom-text); the stamped Message-ID is
/// `<{msg_id}@{from domain}>`. `now_unix` is the Date we add where one is needed.
pub fn prepare(req: &SendRequest, msg_id: &str, now_unix: u64) -> Result<Prepared, MessageError> {
    if !is_dot_atom_text(msg_id) {
        return Err(invalid("internal: message id is malformed"));
    }
    let prepared = match &req.raw {
        Some(raw) => raw::prepare(req, raw, msg_id, now_unix)?,
        None => json::prepare(req, msg_id, now_unix)?,
    };
    if prepared.bytes.len() as u64 > MAX_MESSAGE_BYTES {
        return Err(MessageError::TooLarge);
    }
    Ok(prepared)
}

/// Validate and normalise a message submitted over SMTP (DATA, dot-unstuffed, to the RCPT
/// recipients): the same strict raw parser as `raw` sends, plus the [`Directives`] it carried.
pub fn prepare_submission(
    message: &[u8],
    recipients: &[String],
    msg_id: &str,
    now_unix: u64,
) -> Result<(Prepared, Directives), MessageError> {
    smtp_message(
        message,
        recipients,
        msg_id,
        now_unix,
        MAX_MESSAGE_BYTES,
        true,
    )
}

/// A letter from a mail VM: [`prepare_submission`]'s strict parse, up to the `personal` stream's
/// size. Its `Jkbase-*` fields are stripped unread: a person has no stream or list to name.
pub fn prepare_letter(
    message: &[u8],
    recipients: &[String],
    msg_id: &str,
    now_unix: u64,
) -> Result<Prepared, MessageError> {
    let max = MAX_PERSONAL_MESSAGE_BYTES;
    smtp_message(message, recipients, msg_id, now_unix, max, false).map(|(p, _)| p)
}

fn smtp_message(
    message: &[u8],
    recipients: &[String],
    msg_id: &str,
    now_unix: u64,
    max: u64,
    directives: bool,
) -> Result<(Prepared, Directives), MessageError> {
    if !is_dot_atom_text(msg_id) {
        return Err(invalid("internal: message id is malformed"));
    }
    let (prepared, directives) =
        raw::submission(message, recipients, msg_id, now_unix, max, directives)?;
    if prepared.bytes.len() as u64 > max {
        return Err(MessageError::TooLarge);
    }
    Ok((prepared, directives))
}

/// Is `addr` (an SMTP `RCPT TO` path) a recipient a send may have? The check `to` gets.
pub fn check_recipient(addr: &str) -> Result<(), MessageError> {
    parse_mailbox(addr, Names::Utf8)
        .map(drop)
        .map_err(|e| invalid(format!("RCPT TO: address {}", e.reason())))
}

/// The Message-ID value we stamp, without angle brackets: `{msg_id}@{from domain}`.
fn message_id_for(msg_id: &str, from: &str) -> Result<String, MessageError> {
    let domain = address_domain(from).ok_or_else(|| invalid("from: has no domain"))?;
    Ok(format!("{msg_id}@{domain}"))
}

/// Parse one list of recipient mailboxes (`to`, `cc`, `bcc`), each element exactly one mailbox.
fn parse_recipient_list(
    field: &str,
    list: &[String],
) -> Result<Vec<address::Mailbox>, MessageError> {
    list.iter()
        .enumerate()
        .map(|(i, s)| {
            parse_mailbox(s, Names::Utf8)
                .map_err(|e| invalid(format!("{field}[{i}]: address {}", e.reason())))
        })
        .collect()
}

/// Envelope recipients: dedup by [`canonical_address`] keeping the first spelling and the order,
/// then enforce 1..=[`MAX_RECIPIENTS`]. Every parsed address has a canonical form.
fn envelope<'a>(addrs: impl IntoIterator<Item = &'a str>) -> Result<Vec<String>, MessageError> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for a in addrs {
        let key = canonical_address(a).ok_or_else(|| invalid("a recipient has no valid form"))?;
        if seen.insert(key) {
            out.push(a.to_string());
        }
    }
    if out.is_empty() {
        return Err(invalid("no recipients: give at least one of to, cc, bcc"));
    }
    if out.len() > MAX_RECIPIENTS {
        return Err(invalid(format!(
            "too many recipients: {} after removing duplicates, at most {MAX_RECIPIENTS}",
            out.len()
        )));
    }
    Ok(out)
}

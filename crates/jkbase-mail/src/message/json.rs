//! JSON sends (§4(d)): validated field by field, then built with `mail-builder` — never by string
//! concatenation — so encoding, folding and MIME structure are the builder's, and the only header
//! text a tenant controls is a value we've already refused CR/LF/NUL in (header injection).

use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address;
use mail_builder::headers::date::Date;
use mail_builder::headers::message_id::MessageId;
use mail_builder::headers::text::Text;

use jkbase_common::mail_edge::MAX_MESSAGE_BYTES;

use super::address::{Mailbox, Names, parse_mailbox};
use super::{
    MessageError, Prepared, SendRequest, envelope, invalid, message_id_for, parse_recipient_list,
};

/// Custom headers per message.
pub(super) const MAX_CUSTOM_HEADERS: usize = 50;
/// RFC 5322 §2.1.1 line limit; a custom value longer than a whole line is refused, not folded.
pub(super) const MAX_HEADER_VALUE: usize = 998;
const MAX_HEADER_NAME: usize = 76;

/// Header names a tenant may not set through `headers`: the ones we build from typed fields or
/// stamp ourselves (From/Sender/recipients/Message-ID/Date/MIME), the ones that steer delivery or
/// authentication (Return-Path, Received, DKIM, ARC, Authentication-Results), the one-click
/// unsubscribe pair jkbase injects for marketing (P0-MAIL-11), and the provider/platform control
/// families (`X-SES-*` picks an SES tenant/configuration set — P0-MAIL-2; `Jkbase-*` is ours).
const RESERVED: &[&str] = &[
    "from",
    "sender",
    "to",
    "cc",
    "bcc",
    "reply-to",
    "subject",
    "date",
    "message-id",
    "mime-version",
    "return-path",
    "received",
    "dkim-signature",
    "authentication-results",
    "list-unsubscribe",
    "list-unsubscribe-post",
];
const RESERVED_PREFIXES: &[&str] = &["content-", "arc-", "x-ses-", "jkbase-"];

pub(super) fn prepare(
    req: &SendRequest,
    msg_id: &str,
    now_unix: u64,
) -> Result<Prepared, MessageError> {
    // Cheap bound before any work: the bodies alone already over the cap can't shrink.
    let body_len =
        req.text.as_deref().map_or(0, str::len) + req.html.as_deref().map_or(0, str::len);
    if body_len as u64 > MAX_MESSAGE_BYTES {
        return Err(MessageError::TooLarge);
    }

    let from_s = req
        .from
        .as_deref()
        .ok_or_else(|| invalid("from is required"))?;
    let from = single_mailbox("from", from_s)?;
    let reply_to = req
        .reply_to
        .as_deref()
        .map(|s| single_mailbox("reply_to", s))
        .transpose()?;

    let subject = req
        .subject
        .as_deref()
        .ok_or_else(|| invalid("subject is required"))?;
    check_header_value("subject", subject)?;
    if req.text.is_none() && req.html.is_none() {
        return Err(invalid("at least one of text or html is required"));
    }

    let to = parse_recipient_list("to", &req.to)?;
    let cc = parse_recipient_list("cc", &req.cc)?;
    let bcc = parse_recipient_list("bcc", &req.bcc)?;
    let recipients = envelope(to.iter().chain(&cc).chain(&bcc).map(|m| m.addr.as_str()))?;

    let custom = check_custom_headers(req)?;

    let mut b = MessageBuilder::new().from(to_address(&from));
    if !to.is_empty() {
        b = b.to(to.iter().map(to_address).collect::<Vec<_>>());
    }
    if !cc.is_empty() {
        b = b.cc(cc.iter().map(to_address).collect::<Vec<_>>());
    }
    // Bcc: envelope only. Never `b.bcc(..)` — the provider is handed the envelope explicitly.
    if let Some(r) = &reply_to {
        b = b.reply_to(to_address(r));
    }
    b = b
        .subject(subject)
        .message_id(MessageId::new(message_id_for(msg_id, &from.addr)?))
        .date(Date::new(now_unix as i64));
    for (name, value) in custom {
        b = b.header(name, Text::new(value));
    }
    if let Some(t) = &req.text {
        b = b.text_body(t.as_str());
    }
    if let Some(h) = &req.html {
        b = b.html_body(h.as_str());
    }
    let bytes = b
        .write_to_vec()
        .map_err(|_| invalid("internal: could not build the message"))?;

    Ok(Prepared {
        bytes,
        from: from.addr,
        sender: None,
        recipients,
    })
}

fn single_mailbox(field: &str, s: &str) -> Result<Mailbox, MessageError> {
    parse_mailbox(s, Names::Utf8).map_err(|e| invalid(format!("{field}: address {}", e.reason())))
}

fn to_address(m: &Mailbox) -> Address<'static> {
    Address::new_address(m.name.clone(), m.addr.clone())
}

/// CR, LF and NUL close header injection; the other C0 controls (and DEL) have no business in a
/// header and only exist to confuse a downstream parser, so they go too. HTAB stays.
fn check_header_value(field: &str, v: &str) -> Result<(), MessageError> {
    if v.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(invalid(format!(
            "{field}: contains a control character (CR, LF, NUL…)"
        )));
    }
    Ok(())
}

/// Validate the custom header map. A name is echoed in an error only once it has passed the
/// charset check (so it's at most 76 safe characters).
fn check_custom_headers(req: &SendRequest) -> Result<Vec<(&str, &str)>, MessageError> {
    if req.headers.len() > MAX_CUSTOM_HEADERS {
        return Err(invalid(format!(
            "headers: at most {MAX_CUSTOM_HEADERS} custom headers"
        )));
    }
    let mut out = Vec::with_capacity(req.headers.len());
    for (name, value) in &req.headers {
        if !valid_header_name(name) {
            return Err(invalid(
                "headers: a header name is invalid (1-76 of A-Z a-z 0-9 -)",
            ));
        }
        if is_reserved(name) {
            return Err(invalid(format!("headers: {name} may not be set")));
        }
        check_header_value(&format!("headers.{name}"), value)?;
        if value.len() > MAX_HEADER_VALUE {
            return Err(invalid(format!(
                "headers.{name}: value longer than {MAX_HEADER_VALUE} bytes"
            )));
        }
        out.push((name.as_str(), value.as_str()));
    }
    Ok(out)
}

/// `^[A-Za-z0-9-]{1,76}$`.
fn valid_header_name(n: &str) -> bool {
    (1..=MAX_HEADER_NAME).contains(&n.len())
        && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn is_reserved(n: &str) -> bool {
    let l = n.to_ascii_lowercase();
    RESERVED.contains(&l.as_str()) || RESERVED_PREFIXES.iter().any(|p| l.starts_with(p))
}

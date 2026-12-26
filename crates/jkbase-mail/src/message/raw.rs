//! Raw sends (§4(d)): one strict parser over the header section only — MIME bodies are never
//! parsed (P0-MAIL-4) — then a normalised re-serialisation. The body after the blank line is
//! passed through byte for byte.
//!
//! Strictness is the point: a header section two parsers could split differently (bare LF, a
//! whitespace-only "continuation" some readers take as the end of headers, `From :`) is how a
//! second From or an `X-SES-*` reaches the provider past our checks. So every such shape is
//! refused, not repaired (P0-MAIL-2).
//!
//! Decisions recorded here:
//! - **No body.** A message whose headers end at EOF right after a CRLF (no blank line) is
//!   accepted as body-less; we always emit the terminating blank line. A last header line without
//!   its CRLF is refused (we can't tell a truncated upload from a complete one).
//! - **`DKIM-Signature` is dropped.** The provider re-signs, and we may have removed or added
//!   headers it covered: a stale signature over a changed header set fails verification and is
//!   worse than none.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mail_builder::headers::date::Date;

use jkbase_common::mail_edge::MAX_MESSAGE_BYTES;

use super::address::{Names, is_dot_atom_text, parse_mailbox};
use super::{
    MessageError, Prepared, SendRequest, envelope, invalid, message_id_for, parse_recipient_list,
};

/// RFC 5322 §2.1.1: a line is at most 998 octets plus CRLF.
const MAX_LINE: usize = 998;

/// One header field as it appeared: its name and its exact bytes, every continuation line and
/// CRLF included (re-serialised verbatim; unfolded only for the few fields we parse).
struct Field<'a> {
    name: &'a str,
    raw: &'a [u8],
}

impl Field<'_> {
    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    fn has_prefix(&self, prefix: &str) -> bool {
        self.name.len() >= prefix.len() && self.name[..prefix.len()].eq_ignore_ascii_case(prefix)
    }

    /// The value after the colon with folding CRLFs removed (RFC 5322 §2.2.3 unfolding).
    fn unfolded(&self) -> Vec<u8> {
        let v = &self.raw[self.name.len() + 1..];
        let mut out = Vec::with_capacity(v.len());
        let mut i = 0;
        while i < v.len() {
            if v[i] == b'\r' && v.get(i + 1) == Some(&b'\n') {
                i += 2;
                continue;
            }
            out.push(v[i]);
            i += 1;
        }
        out
    }

    /// Fields that never reach the provider: `X-SES-*` (provider control, P0-MAIL-2), `Bcc`
    /// (envelope is explicit), `Return-Path` (the bounce domain is forced), `Jkbase-*` (ours),
    /// `DKIM-Signature` (see module docs).
    fn stripped(&self) -> bool {
        self.has_prefix("x-ses-")
            || self.has_prefix("jkbase-")
            || self.is("bcc")
            || self.is("return-path")
            || self.is("dkim-signature")
    }
}

pub(super) fn prepare(
    req: &SendRequest,
    raw_b64: &str,
    msg_id: &str,
    now_unix: u64,
) -> Result<Prepared, MessageError> {
    let conflicting = [
        ("from", req.from.is_some()),
        ("cc", !req.cc.is_empty()),
        ("bcc", !req.bcc.is_empty()),
        ("reply_to", req.reply_to.is_some()),
        ("subject", req.subject.is_some()),
        ("text", req.text.is_some()),
        ("html", req.html.is_some()),
        ("headers", !req.headers.is_empty()),
    ];
    if let Some((f, _)) = conflicting.iter().find(|(_, set)| *set) {
        return Err(invalid(format!(
            "raw: {f} may not be given with raw (put it in the message)"
        )));
    }
    if req.to.is_empty() {
        return Err(invalid(
            "raw: to (the envelope recipients) is required with raw",
        ));
    }
    let to = parse_recipient_list("to", &req.to)?;
    let recipients = envelope(to.iter().map(|m| m.addr.as_str()))?;
    let msg = decode(raw_b64)?;
    // The API's stream and list are its own fields: our header fields are only stripped here.
    let (prepared, _) = normalise(&msg, recipients, msg_id, now_unix, false)?;
    Ok(prepared)
}

/// What an SMTP submission says about itself in our own header fields (stripped like every
/// `Jkbase-*` field before anything is sent): `Jkbase-Mail-Stream` (§4(l)) and
/// `Jkbase-Mail-List`, the API's `stream` and `list`. Each at most once; values unparsed here.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Directives {
    pub stream: Option<String>,
    pub list: Option<String>,
}

/// A message as SMTP DATA delivered it (dot-unstuffed, CRLF), to the envelope's `recipients`:
/// the same strict parse and normalisation as an API raw send.
pub(super) fn submission(
    msg: &[u8],
    rcpts: &[String],
    msg_id: &str,
    now_unix: u64,
    max: u64,
    read_directives: bool,
) -> Result<(Prepared, Directives), MessageError> {
    if msg.len() as u64 > max {
        return Err(MessageError::TooLarge);
    }
    let to = parse_recipient_list("RCPT TO", rcpts)?;
    let recipients = envelope(to.iter().map(|m| m.addr.as_str()))?;
    normalise(msg, recipients, msg_id, now_unix, read_directives)
}

fn normalise(
    msg: &[u8],
    recipients: Vec<String>,
    msg_id: &str,
    now_unix: u64,
    read_directives: bool,
) -> Result<(Prepared, Directives), MessageError> {
    let (fields, body) = split_headers(msg)?;
    let directives = if read_directives {
        Directives {
            stream: directive("Jkbase-Mail-Stream", &fields)?,
            list: directive("Jkbase-Mail-List", &fields)?,
        }
    } else {
        Directives::default()
    };

    let from = single("From", &fields)?.ok_or_else(|| invalid("raw: no From header"))?;
    let sender = single("Sender", &fields)?;

    let mids: Vec<&Field> = fields.iter().filter(|f| f.is("message-id")).collect();
    let keep_mid = mids.len() == 1 && well_formed_message_id(&mids[0].unfolded());
    let has_date = fields.iter().any(|f| f.is("date"));

    let mut out = Vec::with_capacity(msg.len() + 128);
    for f in &fields {
        if f.stripped() || (f.is("message-id") && !keep_mid) {
            continue;
        }
        out.extend_from_slice(f.raw);
    }
    if !keep_mid {
        out.extend_from_slice(b"Message-ID: <");
        out.extend_from_slice(message_id_for(msg_id, &from)?.as_bytes());
        out.extend_from_slice(b">\r\n");
    }
    if !has_date {
        out.extend_from_slice(b"Date: ");
        out.extend_from_slice(Date::new(now_unix as i64).to_rfc822().as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);

    let prepared = Prepared {
        bytes: out,
        from,
        sender,
        recipients,
    };
    Ok((prepared, directives))
}

/// The trimmed value of the one `name` field, if present. Two are refused: which one counts
/// would be a guess.
fn directive(name: &str, fields: &[Field]) -> Result<Option<String>, MessageError> {
    let mut found = fields.iter().filter(|f| f.is(name));
    let Some(f) = found.next() else {
        return Ok(None);
    };
    if found.next().is_some() {
        return Err(invalid(format!("raw: more than one {name} header")));
    }
    let v = f.unfolded();
    let v =
        std::str::from_utf8(&v).map_err(|_| invalid(format!("raw: {name} is not valid UTF-8")))?;
    Ok(Some(v.trim_matches([' ', '\t']).to_string()))
}

/// Base64 (standard alphabet, padded) with surrounding whitespace tolerated. The size is bounded
/// from the encoded length first, so a huge upload is refused before it's decoded.
fn decode(raw_b64: &str) -> Result<Vec<u8>, MessageError> {
    let t = raw_b64.trim_matches(|c: char| c.is_ascii_whitespace());
    // Every 4 encoded chars decode to at most 3 bytes.
    if (t.len() as u64 / 4).saturating_mul(3) > MAX_MESSAGE_BYTES {
        return Err(MessageError::TooLarge);
    }
    let msg = STANDARD
        .decode(t)
        .map_err(|_| invalid("raw: not valid base64 (standard alphabet, padded)"))?;
    if msg.len() as u64 > MAX_MESSAGE_BYTES {
        return Err(MessageError::TooLarge);
    }
    Ok(msg)
}

/// Split the header section into fields and return the body (the bytes after the blank line).
fn split_headers(msg: &[u8]) -> Result<(Vec<Field<'_>>, &[u8]), MessageError> {
    let mut fields: Vec<Field> = Vec::new();
    // Start of the field being accumulated, if any.
    let mut cur: Option<(usize, &str)> = None;
    let mut pos = 0;
    let body_start = loop {
        if pos == msg.len() {
            // Headers ended at EOF right after a CRLF: a body-less message (module docs).
            if let Some((start, name)) = cur.take() {
                fields.push(Field {
                    name,
                    raw: &msg[start..pos],
                });
            }
            break pos;
        }
        let line_end = line_end(msg, pos)?;
        let line = &msg[pos..line_end];
        let next = line_end + 2;
        if line.is_empty() {
            if let Some((start, name)) = cur.take() {
                fields.push(Field {
                    name,
                    raw: &msg[start..pos],
                });
            }
            break next;
        }
        if line.len() > MAX_LINE {
            return Err(invalid("raw: a header line is longer than 998 octets"));
        }
        if line.contains(&0) {
            return Err(invalid("raw: a header contains NUL"));
        }
        if line[0] == b' ' || line[0] == b'\t' {
            if cur.is_none() {
                return Err(invalid(
                    "raw: the header section starts with a continuation line",
                ));
            }
            // A whitespace-only line is read as the end of the headers by some parsers: refuse
            // it, or what follows would be a header to them and body to us (or the reverse).
            if line.iter().all(|&b| b == b' ' || b == b'\t') {
                return Err(invalid("raw: a header continuation line is blank"));
            }
        } else {
            if let Some((start, name)) = cur.take() {
                fields.push(Field {
                    name,
                    raw: &msg[start..pos],
                });
            }
            cur = Some((pos, field_name(line)?));
        }
        pos = next;
    };
    if fields.is_empty() {
        return Err(invalid("raw: the message has no headers"));
    }
    Ok((fields, &msg[body_start..]))
}

/// End of the line starting at `pos` (offset of its CR). Every line in the header section must end
/// in CRLF; a bare CR or bare LF is refused, as is a last line cut off before its CRLF.
fn line_end(msg: &[u8], pos: usize) -> Result<usize, MessageError> {
    let rel = msg[pos..]
        .iter()
        .position(|&b| b == b'\r' || b == b'\n')
        .ok_or_else(|| invalid("raw: the header section is not terminated by CRLF"))?;
    let i = pos + rel;
    if msg[i] == b'\n' {
        return Err(invalid(
            "raw: bare LF in the header section (lines must end in CRLF)",
        ));
    }
    if msg.get(i + 1) != Some(&b'\n') {
        return Err(invalid(
            "raw: bare CR in the header section (lines must end in CRLF)",
        ));
    }
    Ok(i)
}

/// `field-name ":"` with the name printable ASCII 33–126 minus `:`, and nothing between name and
/// colon (`From :` is obs-syntax some readers accept and some don't: refused).
fn field_name(line: &[u8]) -> Result<&str, MessageError> {
    let colon = line
        .iter()
        .position(|&b| b == b':')
        .ok_or_else(|| invalid("raw: a header line has no colon"))?;
    let name = &line[..colon];
    if name.is_empty() || !name.iter().all(|&b| (33..=126).contains(&b)) {
        return Err(invalid(
            "raw: a header name is malformed (printable ASCII, no space before the colon)",
        ));
    }
    // All bytes are ASCII-graphic, so this can't fail.
    std::str::from_utf8(name).map_err(|_| invalid("raw: a header name is malformed"))
}

/// The addr-spec of the one `name` header, if present: at most one such header, holding exactly
/// one mailbox. The error names the header, never its value.
fn single(name: &str, fields: &[Field]) -> Result<Option<String>, MessageError> {
    let mut found = fields.iter().filter(|f| f.is(name));
    let Some(f) = found.next() else {
        return Ok(None);
    };
    if found.next().is_some() {
        return Err(invalid(format!("raw: more than one {name} header")));
    }
    let v = f.unfolded();
    let v = std::str::from_utf8(&v)
        .map_err(|_| invalid(format!("raw: {name} contains non-ASCII characters")))?;
    let m = parse_mailbox(v, Names::AsciiOnly)
        .map_err(|e| invalid(format!("raw: {name} {}", e.reason())))?;
    Ok(Some(m.addr))
}

/// `<id-left@id-right>` with both halves dot-atom-text, optional surrounding WSP, nothing else.
fn well_formed_message_id(v: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(v) else {
        return false;
    };
    let s = s.trim_matches(|c| c == ' ' || c == '\t');
    let Some(inner) = s.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
        return false;
    };
    let Some((l, r)) = inner.split_once('@') else {
        return false;
    };
    is_dot_atom_text(l) && is_dot_atom_text(r)
}

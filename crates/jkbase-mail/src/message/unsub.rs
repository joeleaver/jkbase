//! jkbase's one-click unsubscribe headers on marketing mail (design §4(l), P0-MAIL-11), and the
//! body hash the bulk-on-transactional flag counts.
//!
//! Both work on a message [`super::prepare`] already normalised: CRLF header lines, the header
//! section ending in a blank line. The tenant's own `List-Unsubscribe` / `List-Unsubscribe-Post`
//! fields (a raw send may carry them; a JSON send can't set them) are removed and jkbase's put
//! first, so exactly one of each reaches the provider, and the provider's DKIM signature covers
//! them (it signs every header present).

use jkbase_common::mail_marketing::UnsubHeaders;
use sha2::{Digest, Sha256};

/// Where the header section ends: the index just past its last CRLF (the blank line follows).
fn head_end(msg: &[u8]) -> usize {
    msg.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(msg.len(), |i| i + 2)
}

fn is_unsub_field(line: &[u8]) -> bool {
    let Some(colon) = line.iter().position(|b| *b == b':') else {
        return false;
    };
    let name = &line[..colon];
    name.eq_ignore_ascii_case(b"list-unsubscribe")
        || name.eq_ignore_ascii_case(b"list-unsubscribe-post")
}

/// The message with jkbase's unsubscribe headers in place of any the tenant set. `None` if a
/// header value isn't a single safe line (never, for values the server builds).
pub fn set_unsubscribe(msg: &[u8], h: &UnsubHeaders) -> Option<Vec<u8>> {
    let safe = |v: &str| !v.is_empty() && v.bytes().all(|b| (0x20..0x7f).contains(&b));
    if !safe(&h.list_unsubscribe) || !safe(&h.list_unsubscribe_post) {
        return None;
    }
    let end = head_end(msg);
    let mut out = Vec::with_capacity(msg.len() + 256);
    // Folded after the comma: each line stays well under 998 octets, and relaxed DKIM
    // canonicalisation (what the provider signs with) unfolds it the same everywhere.
    out.extend_from_slice(b"List-Unsubscribe: ");
    out.extend_from_slice(h.list_unsubscribe.replace(", ", ",\r\n ").as_bytes());
    out.extend_from_slice(b"\r\nList-Unsubscribe-Post: ");
    out.extend_from_slice(h.list_unsubscribe_post.as_bytes());
    out.extend_from_slice(b"\r\n");
    let mut dropping = false;
    for line in msg[..end].split_inclusive(|b| *b == b'\n') {
        let continuation = line.first().is_some_and(|b| *b == b' ' || *b == b'\t');
        if !continuation {
            dropping = is_unsub_field(line);
        }
        if !dropping {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(&msg[end..]);
    Some(out)
}

/// 128 bits of SHA-256 over the body (everything after the header section's blank line), hex: the
/// same newsletter to many recipients hashes the same whatever its Message-ID, Date or To.
pub fn body_hash(msg: &[u8]) -> String {
    let end = head_end(msg);
    let body = msg.get(end + 2..).unwrap_or_default();
    Sha256::digest(body)[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h() -> UnsubHeaders {
        UnsubHeaders {
            list_unsubscribe: "<https://mail.x.test/u/tok>, <mailto:u-tok@unsub.m.x.test>".into(),
            list_unsubscribe_post: "List-Unsubscribe=One-Click".into(),
        }
    }

    #[test]
    fn replaces_tenant_fields_folded_or_not() {
        let msg = b"From: a@b.test\r\nlist-unsubscribe: <https://evil.test>,\r\n <mailto:x@evil.test>\r\nSubject: hi\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nList-Unsubscribe: body text stays\r\n";
        let out = String::from_utf8(set_unsubscribe(msg, &h()).unwrap()).unwrap();
        assert!(out.starts_with(
            "List-Unsubscribe: <https://mail.x.test/u/tok>,\r\n <mailto:u-tok@unsub.m.x.test>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\nFrom: a@b.test\r\nSubject: hi\r\n\r\n"
        ), "{out}");
        assert!(!out.contains("evil"));
        assert!(out.ends_with("\r\n\r\nList-Unsubscribe: body text stays\r\n"));
        assert_eq!(out.matches("List-Unsubscribe-Post").count(), 1);
    }

    #[test]
    fn refuses_unsafe_values() {
        let mut bad = h();
        bad.list_unsubscribe.push_str("\r\nBcc: x@y");
        assert!(set_unsubscribe(b"From: a@b\r\n\r\n", &bad).is_none());
    }

    #[test]
    fn body_hash_ignores_headers() {
        let a = body_hash(b"To: one@x\r\nMessage-ID: <1@x>\r\n\r\nHello");
        let b = body_hash(b"To: two@x\r\nMessage-ID: <2@x>\r\n\r\nHello");
        assert_eq!(a, b);
        assert_eq!(a.len(), 32);
        assert_ne!(a, body_hash(b"To: two@x\r\n\r\nHello!"));
    }
}

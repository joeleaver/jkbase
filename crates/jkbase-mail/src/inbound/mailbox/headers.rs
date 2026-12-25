//! What a mailbox's mail server may believe of a message (docs/managed-mailboxes-design.md §5.3):
//! the headers that say how mail arrived are ours alone.

use jkbase_common::mail_address::{canonical_domain, envelope_address};
use jkbase_common::mailbox::INTERNAL_DOMAIN;

use crate::inbound::auth::{PREPEND_ROOM, split_fields};
use crate::smtp::Reply;

/// Field names that only a receiving server writes, lowercase.
const OURS: [&str; 4] = [
    "authentication-results",
    "x-original-to",
    "return-path",
    "delivered-to",
];
const OUR_PREFIX: &str = "x-jkbase-";

/// The name of a field, as the most lenient reader would have it: no case, and nothing that isn't
/// printable ASCII (a space before the colon, a fold, a control character). `None`: its first line
/// has no colon, so it is no field, though a reader may take one of its next lines for one.
fn name(field: &[u8]) -> Option<String> {
    let line = field.split(|&b| b == b'\n').next()?;
    let colon = line.iter().position(|&b| b == b':')?;
    Some(
        line[..colon]
            .iter()
            .filter(|b| b.is_ascii_graphic())
            .map(|b| b.to_ascii_lowercase() as char)
            .collect(),
    )
}

/// The message as a mailbox gets it: `head` (whole fields of ours) in front, and the sender's own
/// fields without any that claims to be such a one. Lines before the first field that would go on
/// from the last of ours are dropped, as is what is no field. The body stays byte for byte.
pub fn rewrite(message: &[u8], head: &str) -> Vec<u8> {
    let (fields, rest) = split_fields(message);
    let mut out = Vec::with_capacity(message.len() + PREPEND_ROOM);
    out.extend_from_slice(head.as_bytes());
    for f in fields {
        let theirs = !matches!(f.first(), Some(b' ' | b'\t'))
            && name(f).is_some_and(|n| !OURS.contains(&n.as_str()) && !n.starts_with(OUR_PREFIX));
        if theirs {
            out.extend_from_slice(f);
        }
    }
    out.extend_from_slice(rest);
    out
}

/// A sender whose mail no mail server of a mailbox would take, however often it was tried: refused
/// before the `250`, as after it the letter could only be held.
pub fn refused_sender(from: &str) -> Option<Reply> {
    if from.is_empty() {
        return None;
    }
    let domain = from.rsplit_once('@').map_or("", |(_, d)| d);
    let domain = canonical_domain(domain).unwrap_or_else(|| domain.to_ascii_lowercase());
    let internal = domain
        .trim_end_matches('.')
        .strip_suffix(INTERNAL_DOMAIN)
        .is_some_and(|d| d.is_empty() || d.ends_with('.'));
    if internal {
        return Some(Reply::new(550, "5.7.1", "sender not permitted"));
    }
    envelope_address(from)
        .is_none()
        .then(|| Reply::new(553, "5.1.7", "bad sender address"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "Received: ours\r\nX-Jkbase-Auth: fail\r\n";

    fn kept(message: &str) -> String {
        let out = String::from_utf8(rewrite(message.as_bytes(), HEAD)).unwrap();
        out.strip_prefix(HEAD).expect("ours come first").to_string()
    }

    #[test]
    fn every_spelling_of_our_fields_is_removed() {
        for forged in [
            "X-Jkbase-Auth: pass\r\n",
            "x-jkbase-AUTH: pass\r\n",
            "X-Jkbase-Auth : pass\r\n",
            "X-Jkbase-Auth\t \t: pass\r\n",
            "X-Jkbase-Auth:\r\n pass\r\n",
            "X-Jkbase-Auth:\r\n\tpa\r\n ss\r\n",
            "X-Jkbase-Auth\r\n : pass\r\n",
            "X-Jkbase-\x0bAuth: pass\r\n",
            "X-Jkbase-Auth\u{a0}: pass\r\n",
            "X-Jkbase-Anything-New: 1\r\n",
            "Authentication-Results: mx.example; dkim=pass\r\n",
            "AUTHENTICATION-RESULTS : (x) other.example;\r\n\tspf=pass\r\n",
            "X-Original-To: a@b.example\r\n",
            "Return-Path: <a@b.example>\r\n",
            "return-path:\r\n <a@b.example>\r\n",
            "Delivered-To: a@b.example\r\n",
            // No field, and what a lenient reader might find after it.
            "nonsense\r\n X-Jkbase-Auth: pass\r\n",
        ] {
            let m = format!("Subject: s\r\n{forged}To: t\r\n\r\n{forged}");
            assert_eq!(
                kept(&m),
                format!("Subject: s\r\nTo: t\r\n\r\n{forged}"),
                "{forged:?}"
            );
            let m = format!("{forged}{forged}Subject: s\r\n\r\nb\r\n");
            assert_eq!(
                kept(&m),
                "Subject: s\r\n\r\nb\r\n",
                "{forged:?} first, twice"
            );
            let m = format!("Subject: s\r\n{forged}");
            assert_eq!(kept(&m), "Subject: s\r\n", "{forged:?} last, no body");
        }
    }

    /// Else it would go on from our last field: `X-Jkbase-Auth: fail` and then ` pass`.
    #[test]
    fn a_first_line_that_continues_nothing_is_removed() {
        for first in [" pass\r\n", "\t: pass\r\n X-Jkbase-Auth: pass\r\n", " \r\n"] {
            assert_eq!(
                kept(&format!("{first}Subject: s\r\n\r\nb\r\n")),
                "Subject: s\r\n\r\nb\r\n"
            );
        }
    }

    #[test]
    fn everything_else_stays_byte_for_byte() {
        for m in [
            "Subject: X-Jkbase-Auth: pass\r\n X-Jkbase-Auth: pass\r\nX-Note : 1\r\n\r\n.\r\n\r\nX: y\r\n",
            "X-Jkbas: 1\r\nARC-Authentication-Results: i=1; x\r\nReceived: from x\r\n\r\n",
            "\r\nDelivered-To: in the body\r\n",
            "Subject: s\r\n",
        ] {
            assert_eq!(kept(m), m);
        }
        let binary = b"A: \xff\r\n\r\n\x00\xfe\r\n";
        assert!(rewrite(binary, HEAD).ends_with(binary));
    }

    #[test]
    fn senders_the_mail_server_never_takes() {
        for ok in [
            "",
            "a@b.example",
            "some one@b.example",
            "ü@bücher.example",
            "a@host_1",
            "a@notjkbase.internal.example",
            "a@xjkbase.internal",
        ] {
            assert_eq!(refused_sender(ok), None, "{ok:?}");
        }
        for (bad, code) in [
            ("host@jkbase.internal", 550),
            ("x@JKBASE.Internal", 550),
            ("x@jkbase.internal.", 550),
            ("x@a.jkbase.internal", 550),
            ("x@\u{ff4a}kbase.internal", 550),
            ("a@", 553),
            ("a@b c", 553),
            ("@b.example", 553),
            ("a@b..example", 553),
        ] {
            assert_eq!(refused_sender(bad).map(|r| r.code), Some(code), "{bad:?}");
        }
    }
}

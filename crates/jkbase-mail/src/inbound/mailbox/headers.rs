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

/// A field's name as RFC 5322 has it: printable ASCII, then perhaps blanks, then the colon.
pub(crate) fn name(field: &[u8]) -> Option<&[u8]> {
    let colon = field.iter().position(|&b| b == b':')?;
    let name = field[..colon].trim_ascii_end();
    let blanks = &field[name.len()..colon];
    let plain = !name.is_empty() && name.iter().all(u8::is_ascii_graphic);
    (plain && blanks.iter().all(|b| matches!(b, b' ' | b'\t'))).then_some(name)
}

/// Every line of the header block is a field or goes on from one. Readers differ on the rest: one
/// ends the header there, the next skips the line. So the author we authenticate might not be the
/// one that the user is shown, under our `pass`.
pub fn well_formed(message: &[u8]) -> bool {
    split_fields(message)
        .0
        .into_iter()
        .all(|f| name(f).is_some())
}

/// The message as a mailbox gets it, if it is [`well_formed`]: `head` (whole fields of ours) in
/// front, and the sender's own fields without any that claims to be such a one. The rest stays byte
/// for byte.
pub fn rewrite(message: &[u8], head: &str) -> Vec<u8> {
    let (fields, rest) = split_fields(message);
    let mut out = Vec::with_capacity(message.len() + PREPEND_ROOM);
    out.extend_from_slice(head.as_bytes());
    for f in fields {
        let theirs = name(f).is_some_and(|n| {
            let n = n.to_ascii_lowercase();
            !OURS.iter().any(|o| o.as_bytes() == n) && !n.starts_with(OUR_PREFIX.as_bytes())
        });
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
            "X-Jkbase-Anything-New: 1\r\n",
            "Authentication-Results: mx.example; dkim=pass\r\n",
            "AUTHENTICATION-RESULTS : (x) other.example;\r\n\tspf=pass\r\n",
            "X-Original-To: a@b.example\r\n",
            "Return-Path: <a@b.example>\r\n",
            "return-path:\r\n <a@b.example>\r\n",
            "Delivered-To: a@b.example\r\n",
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

    #[test]
    fn what_readers_differ_on_is_no_header() {
        for bad in [
            "nonsense\r\n",
            "nonsense\r\n X-Jkbase-Auth: pass\r\n",
            "X-Jkbase-Auth\r\n : pass\r\n",
            "X-Jkbase-\x0bAuth: pass\r\n",
            "X-Jkbase-Auth\u{a0}: pass\r\n",
            "X-Jkbase-Auth\x0c: pass\r\n",
            ": pass\r\n",
            "From a@b.example Fri Dec 25 10:00:00\r\n",
        ] {
            for m in [
                format!("{bad}Subject: s\r\n\r\nb"),
                format!("Subject: s\r\n{bad}\r\nb"),
                format!("Subject: s\r\n{bad}To: t\r\n"),
            ] {
                assert!(!well_formed(m.as_bytes()), "{m:?}");
            }
            assert!(well_formed(format!("A: b\r\n\r\n{bad}").as_bytes()));
        }
        // Would go on from our last field.
        for first in [
            " pass\r\n",
            "\t: pass\r\n",
            " From: a@b.example\r\n",
            " \r\n",
        ] {
            assert!(!well_formed(format!("{first}A: b\r\n\r\n").as_bytes()));
        }
        assert!(well_formed(b"") && well_formed(b"\r\nbody"));
    }

    #[test]
    fn everything_else_stays_byte_for_byte() {
        for m in [
            "Subject: X-Jkbase-Auth: pass\r\n X-Jkbase-Auth: pass\r\nX-Note : 1\r\n\r\n.\r\n\r\nX: y\r\n",
            "X-Jkbas: 1\r\nARC-Authentication-Results: i=1; x\r\nReceived: from x\r\n\r\n",
            "\r\nDelivered-To: in the body\r\n",
            "Subject: s\r\n",
        ] {
            assert!(well_formed(m.as_bytes()));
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

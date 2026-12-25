//! The one canonical form of a mail address, used wherever mail identity is compared or keyed:
//! suppression and unsubscribe keys, send records, provider-event matching, the inbound ledger and
//! RCPT duplicate checks. Two spellings of one mailbox must never be two identities: a suppressed
//! address re-spelled would be mailed again (platform reputation, every tenant's deliverability),
//! a provider bounce for it would match no send, and one inbound message would be delivered and
//! counted twice. Both the edge and the server apply it; the server never relies on the edge
//! having done so.

use crate::config::is_local_char;
use crate::mail_inbound::valid_envelope_from;

/// RFC 5321 §4.5.3.1.1.
const MAX_LOCAL: usize = 64;
/// RFC 5321 §4.5.3.1.3: a path is at most 256 octets including the angle brackets.
const MAX_ADDRESS: usize = 254;

/// The canonical form of an addr-spec, or `None` if it has none (it is then refused, never
/// stored):
///
/// - **Local part:** a dot-atom (RFC 5322 `atext`, and RFC 6531 non-ASCII), ASCII-lowercased
///   (providers treat local parts case-insensitively, so folding is the direction in which a
///   suppression can't be dodged). A quoted local part whose content is a dot-atom is the same
///   mailbox (RFC 5321 §4.1.2) and is unquoted; any other quoted local part is refused, as no
///   form of it compares safely with the rest.
/// - **Domain:** lowercased and IDNA-mapped to A-labels (UTS #46, strict: STD3 LDH, hyphen and
///   DNS length rules), at least two labels. A trailing dot, an address literal, or anything
///   else that isn't a hostname is refused.
///
/// Idempotent: the canonical form of a canonical form is itself. No whitespace is trimmed: an
/// address with any is refused.
pub fn canonical_address(addr: &str) -> Option<String> {
    let (local, domain) = addr.rsplit_once('@')?;
    let local = match local.strip_prefix('"') {
        Some(rest) => unquote(rest.strip_suffix('"')?)?,
        None => local.to_string(),
    };
    if local.len() > MAX_LOCAL || !is_dot_atom(&local) {
        return None;
    }
    let domain = canonical_domain(domain)?;
    let out = format!("{}@{domain}", local.to_ascii_lowercase());
    (out.len() <= MAX_ADDRESS).then_some(out)
}

/// A mail domain's canonical form: lowercase A-labels, ≥ 2 labels, no trailing dot.
pub fn canonical_domain(domain: &str) -> Option<String> {
    if domain.is_empty() || domain.ends_with('.') {
        return None;
    }
    // Strict UTS #46 also refuses an empty label, a trailing root dot and an over-long name.
    let d = idna::domain_to_ascii_strict(domain).ok()?;
    d.contains('.').then_some(d)
}

/// An envelope address as it is written in an SMTP command or a header, from the form our SMTP
/// parser keeps, which is without the quotes of its local part: `some one@example.com` gets them
/// back, as every server refuses it so. `None` if no server would take it: the parser also lets
/// through `a@` and, by quotes in the domain, `a@b c`.
///
/// Not an identity ([`canonical_address`] is). A single label and `_` are allowed in the domain,
/// as senders in use have them. The result ends neither a command nor a header.
pub fn envelope_address(kept: &str) -> Option<String> {
    if !valid_envelope_from(kept) {
        return None;
    }
    let (local, domain) = kept.rsplit_once('@')?;
    let in_label = |c: char| c.is_ascii_alphanumeric() || !c.is_ascii() || c == '-' || c == '_';
    if local.is_empty()
        || !domain
            .split('.')
            .all(|label| !label.is_empty() && label.chars().all(in_label))
    {
        return None;
    }
    let plain =
        |c: char| c.is_ascii_alphanumeric() || !c.is_ascii() || "!#$%&'*+-/=?^_`{|}~".contains(c);
    if local
        .split('.')
        .all(|atom| !atom.is_empty() && atom.chars().all(plain))
    {
        return Some(kept.to_string());
    }
    let local = local.replace('\\', "\\\\").replace('"', "\\\"");
    Some(format!("\"{local}\"@{domain}"))
}

/// A quoted-string's content (between the quotes): quoted-pairs unescaped. `None` on a bare `"`
/// or a dangling `\`.
fn unquote(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?),
            '"' => return None,
            c => out.push(c),
        }
    }
    Some(out)
}

fn is_dot_atom(s: &str) -> bool {
    !s.is_empty()
        && s.split('.')
            .all(|atom| !atom.is_empty() && atom.chars().all(|c| c != '.' && is_local_char(c)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_form_per_mailbox() {
        for (spelling, canonical) in [
            ("a@x.com", "a@x.com"),
            ("A.B@Example.COM", "a.b@example.com"),
            // Quoted dot-atom content is the same mailbox, unquoted.
            ("\"a\"@x.com", "a@x.com"),
            ("\"A.b\"@X.com", "a.b@x.com"),
            ("\"a\\.b\"@x.com", "a.b@x.com"),
            // U-label and A-label are one domain.
            ("a@bücher.de", "a@xn--bcher-kva.de"),
            ("a@xn--bcher-kva.de", "a@xn--bcher-kva.de"),
            ("a@XN--BCHER-KVA.DE", "a@xn--bcher-kva.de"),
            ("a@BÜCHER.de", "a@xn--bcher-kva.de"),
            // RFC 6531 local parts are kept (ASCII part folded).
            ("Jörg@x.com", "jörg@x.com"),
        ] {
            assert_eq!(
                canonical_address(spelling).as_deref(),
                Some(canonical),
                "{spelling:?}"
            );
            assert_eq!(
                canonical_address(canonical).as_deref(),
                Some(canonical),
                "idempotent: {canonical:?}"
            );
        }
    }

    #[test]
    fn refuses_what_has_no_safe_form() {
        for bad in [
            "",
            "a",
            "@x.com",
            "a@",
            "a@x.com.",
            "a@x..com",
            "a@.x.com",
            "a@com",
            "a@[127.0.0.1]",
            "a@x_y.com",
            "a@-x.com",
            "a@xn--zz.com",
            " a@x.com",
            "a@x.com ",
            "a b@x.com",
            ".a@x.com",
            "a.@x.com",
            "a..b@x.com",
            "\"a b\"@x.com",
            "\"a@b\"@x.com",
            "\"\"@x.com",
            "\"a\"b\"@x.com",
            "\"a\\\"@x.com",
            "\"a@x.com",
            "a\"@x.com",
            "a\r@x.com",
            "<a@x.com>",
        ] {
            assert_eq!(canonical_address(bad), None, "{bad:?}");
        }
        let long_local = format!("{}@x.com", "a".repeat(65));
        assert_eq!(canonical_address(&long_local), None);
        let label = "b".repeat(63);
        let long = format!(
            "{}@{label}.{label}.{label}.{}.com",
            "a".repeat(64),
            "c".repeat(20)
        );
        assert!(long.len() > MAX_ADDRESS && long.len() - 65 <= 253);
        assert_eq!(canonical_address(&long), None);
    }
}

//! The one strict mailbox parser (§4(d), P0-MAIL-2). Every address the policy gate sees — header
//! From/Sender of a raw send, every JSON from/reply_to/to/cc/bcc — goes through here.
//!
//! Deliberately a subset of RFC 5322: no comments, no group syntax, no route addresses, no
//! domain literals, no obs-local-part, one mailbox per call. Anything a lenient parser (SES, a
//! mail client) could read as a *different* address than ours is refused rather than normalised:
//! the From policy checks must be the only From anyone downstream can see.

use jkbase_common::mail_address::canonical_address;

/// A parsed mailbox. `addr` is the addr-spec as written, but a quoted local part unquoted (only a
/// dot-atom one is admitted); `name` is the display name as text (quoted-string unescaped, phrase
/// words joined by one space), never consulted for policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Mailbox {
    pub name: Option<String>,
    pub addr: String,
}

/// Where the mailbox came from decides one thing: whether a display name may carry raw UTF-8.
/// JSON names go through `mail-builder`, which RFC 2047-encodes them; raw headers must already be
/// 7-bit (non-ASCII names there arrive as encoded-words). The addr-spec is ASCII-only either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Names {
    AsciiOnly,
    Utf8,
}

/// Why a mailbox was refused. Rendered with the field label only — never the offending value,
/// since error strings go back to the tenant and into logs (P0-MAIL-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AddrError {
    Empty,
    Control,
    NonAscii,
    Comment,
    Group,
    Route,
    Multiple,
    EncodedWord,
    BadDisplayName,
    BadLocal,
    BadDomain,
    Malformed,
}

impl AddrError {
    pub(super) fn reason(self) -> &'static str {
        match self {
            AddrError::Empty => "is empty",
            AddrError::Control => "contains a control character (CR, LF, NUL…)",
            AddrError::NonAscii => "contains non-ASCII characters",
            AddrError::Comment => "contains a comment; comments are not allowed",
            AddrError::Group => "uses group syntax; give single mailboxes",
            AddrError::Route => "uses a route address",
            AddrError::Multiple => "holds more than one mailbox",
            AddrError::EncodedWord => {
                "has an encoded-word in the address; only display names may be encoded"
            }
            AddrError::BadDisplayName => "has a malformed display name",
            AddrError::BadLocal => "has a malformed local part",
            AddrError::BadDomain => "has a malformed domain",
            AddrError::Malformed => "is not a valid mailbox",
        }
    }
}

const MAX_LOCAL: usize = 64;
const MAX_DOMAIN: usize = 253;
const MAX_LABEL: usize = 63;

fn is_wsp(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// RFC 5322 `atext` (ASCII).
fn is_atext(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b)
}

/// One mailbox: a bare addr-spec, or `[display-name] <addr-spec>`.
pub(super) fn parse_mailbox(input: &str, names: Names) -> Result<Mailbox, AddrError> {
    let bytes = input.as_bytes();
    // CR/LF/NUL first: header injection is the attack this whole module exists for.
    if bytes.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(AddrError::Control);
    }
    if names == Names::AsciiOnly && !input.is_ascii() {
        return Err(AddrError::NonAscii);
    }
    let s = input.trim_matches(|c| c == ' ' || c == '\t');
    if s.is_empty() {
        return Err(AddrError::Empty);
    }
    let angle = scan_specials(s)?;
    match angle {
        None => {
            let addr = parse_addr_spec(s)?;
            Ok(Mailbox { name: None, addr })
        }
        Some(open) => {
            let close = s.len() - 1;
            if s.as_bytes()[close] != b'>' {
                return Err(AddrError::Malformed);
            }
            let name = parse_phrase(&s[..open], names)?;
            let inner = &s[open + 1..close];
            if inner.starts_with('@') {
                return Err(AddrError::Route);
            }
            let addr = parse_addr_spec(inner)?;
            Ok(Mailbox { name, addr })
        }
    }
}

/// Walks the mailbox outside quoted-strings, refusing every special that means "not exactly one
/// plain mailbox", and returns the offset of the single `<` if there is one.
fn scan_specials(s: &str) -> Result<Option<usize>, AddrError> {
    let b = s.as_bytes();
    let (mut in_quote, mut esc) = (false, false);
    let (mut open, mut close) = (None::<usize>, None::<usize>);
    for (i, &c) in b.iter().enumerate() {
        if in_quote {
            match (esc, c) {
                (true, _) => esc = false,
                (false, b'\\') => esc = true,
                (false, b'"') => in_quote = false,
                _ => {}
            }
            continue;
        }
        match c {
            b'"' => in_quote = true,
            b'(' | b')' => return Err(AddrError::Comment),
            b',' => return Err(AddrError::Multiple),
            b';' => return Err(AddrError::Group),
            b':' => {
                // Inside `<…>` a colon is a route (`<@relay:a@b>`); outside, a group name.
                return Err(if open.is_some() && close.is_none() {
                    AddrError::Route
                } else {
                    AddrError::Group
                });
            }
            b'<' => {
                if open.is_some() {
                    return Err(AddrError::Multiple);
                }
                open = Some(i);
            }
            b'>' => {
                if open.is_none() || close.is_some() {
                    return Err(AddrError::Malformed);
                }
                close = Some(i);
            }
            _ => {}
        }
    }
    if in_quote {
        return Err(AddrError::Malformed);
    }
    match (open, close) {
        (None, None) => Ok(None),
        (Some(o), Some(_)) => Ok(Some(o)),
        _ => Err(AddrError::Malformed),
    }
}

/// The display name before `<`: words (atoms or quoted-strings) separated by WSP. Atoms may carry
/// `.` (obs-phrase: "Acme Inc.") and, for JSON names, UTF-8. Encoded-words are plain atoms here —
/// they're legal only in this position, and nothing reads an address out of them.
fn parse_phrase(s: &str, names: Names) -> Result<Option<String>, AddrError> {
    let b = s.as_bytes();
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    loop {
        while i < b.len() && is_wsp(b[i]) {
            i += 1;
        }
        if i == b.len() {
            break;
        }
        if b[i] == b'"' {
            let (text, end) = parse_quoted(b, i, names).ok_or(AddrError::BadDisplayName)?;
            words.push(text);
            i = end;
        } else {
            let start = i;
            while i < b.len() && !is_wsp(b[i]) && b[i] != b'"' {
                let c = b[i];
                let ok = is_atext(c) || c == b'.' || (c >= 0x80 && names == Names::Utf8);
                if !ok {
                    return Err(AddrError::BadDisplayName);
                }
                i += 1;
            }
            words.push(s[start..i].to_string());
        }
        // Words must be separated: `"a"b` and `a"b"` are not phrases.
        if i < b.len() && !is_wsp(b[i]) {
            return Err(AddrError::BadDisplayName);
        }
    }
    Ok((!words.is_empty()).then(|| words.join(" ")))
}

/// A quoted-string starting at `b[start] == '"'`: returns its unescaped text and the offset after
/// the closing quote. qtext is printable ASCII (plus UTF-8 for JSON names) and WSP; a
/// quoted-pair escapes one VCHAR or WSP.
fn parse_quoted(b: &[u8], start: usize, names: Names) -> Option<(String, usize)> {
    let mut out = Vec::new();
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'"' => return Some((String::from_utf8(out).ok()?, i + 1)),
            b'\\' => {
                let n = *b.get(i + 1)?;
                if !(n.is_ascii_graphic() || is_wsp(n)) {
                    return None;
                }
                out.push(n);
                i += 2;
            }
            c if c.is_ascii_graphic() || is_wsp(c) => {
                out.push(c);
                i += 1;
            }
            c if c >= 0x80 && names == Names::Utf8 => {
                out.push(c);
                i += 1;
            }
            _ => return None,
        }
    }
    None
}

/// `local@domain`, ASCII only. Local part: dot-atom, or a quoted-string whose content is a dot-atom
/// (returned unquoted: the same mailbox, in the one form suppression and events compare), 1–64
/// octets; any other quoted local part is refused. Domain: dot-atom of LDH labels, ≥2 labels,
/// each 1–63, total ≤253, no edge hyphens (no domain literals). The result always has a
/// [`canonical_address`] (the server re-derives it; this keeps the spelling's case).
pub(super) fn parse_addr_spec(s: &str) -> Result<String, AddrError> {
    if !s.is_ascii() {
        return Err(AddrError::NonAscii);
    }
    let b = s.as_bytes();
    if b.is_empty() {
        return Err(AddrError::Empty);
    }
    let (unquoted, at) = if b[0] == b'"' {
        let (text, end) = parse_quoted(b, 0, Names::AsciiOnly).ok_or(AddrError::BadLocal)?;
        if !is_dot_atom(text.as_bytes()) || b.get(end) != Some(&b'@') {
            return Err(AddrError::BadLocal);
        }
        (Some(text), end)
    } else {
        let at = s.find('@').ok_or(AddrError::Malformed)?;
        if !is_dot_atom(&b[..at]) {
            return Err(if at == 0 {
                AddrError::Empty
            } else {
                AddrError::BadLocal
            });
        }
        (None, at)
    };
    let local = unquoted.as_deref().unwrap_or(&s[..at]);
    if local.len() > MAX_LOCAL {
        return Err(AddrError::BadLocal);
    }
    // `=?…?=` is legal atext, but a decoder downstream could turn it into a different address:
    // the address must be the address as written (P0-MAIL-2).
    if local.contains("=?") {
        return Err(AddrError::EncodedWord);
    }
    let domain = &s[at + 1..];
    if domain.is_empty() {
        return Err(AddrError::Empty);
    }
    if !is_ldh_domain(domain) {
        return Err(AddrError::BadDomain);
    }
    let addr = format!("{local}@{domain}");
    // LDH still admits names IDNA refuses (`ab--c.example`, a bad `xn--` label), which the server
    // would refuse at authorize: refuse them here, with the reason.
    if canonical_address(&addr).is_none() {
        return Err(AddrError::BadDomain);
    }
    Ok(addr)
}

fn is_dot_atom(b: &[u8]) -> bool {
    !b.is_empty()
        && b.split(|&c| c == b'.')
            .all(|atom| !atom.is_empty() && atom.iter().all(|&c| is_atext(c)))
}

fn is_ldh_domain(d: &str) -> bool {
    if d.len() > MAX_DOMAIN {
        return false;
    }
    let labels: Vec<&str> = d.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            let lb = l.as_bytes();
            (1..=MAX_LABEL).contains(&lb.len())
                && lb.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'-')
                && lb[0] != b'-'
                && lb[lb.len() - 1] != b'-'
        })
}

/// `dot-atom-text` — used for Message-ID halves.
pub(super) fn is_dot_atom_text(s: &str) -> bool {
    is_dot_atom(s.as_bytes())
}

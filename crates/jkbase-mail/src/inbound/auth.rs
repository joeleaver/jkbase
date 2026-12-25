//! Inbound authentication (design §4(h)) and the header work around it (§4(b)).
//!
//! - [`check_headers`]: header-block size and field-count limits.
//! - [`strip_our_results`]: any `Authentication-Results` carrying our authserv-id is removed
//!   before ours goes on (RFC 8601 §5), so a sender can't hand a tenant a forged `dkim=pass`.
//! - [`MailAuthenticator`]: SPF, DKIM, DMARC and ARC with `mail-auth`. None of it parses MIME
//!   (P0-MAIL-4): DKIM and ARC need the header fields and a canonical body hash, nothing more.
//! - [`dmarc_rejects`]: DMARC `p=reject` failing → `550` at end of DATA, unless an ARC chain that
//!   validates was last sealed by a sealer we trust (a mailing list or forwarder we name).
//! - [`author_domain`]: exactly one `From` field naming one domain, else `550`. DMARC exempts a
//!   message without a single author domain (RFC 7489 §6.6.1), so letting one through would
//!   let a sender put `From: ceo@bank` beside a second `From` and skip the bank's `p=reject`.
//! - A check that can't finish (the time bound, or the DMARC record's lookup failing) is `451`:
//!   a sender who can slow the lookups down must not turn a `p=reject` into an accept.

use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;
use mail_auth::dmarc::Policy;
use mail_auth::spf::verify::SpfParameters;
use mail_auth::{
    AuthenticatedMessage, AuthenticationResults, DkimResult, DmarcResult, MessageAuthenticator,
};

/// The header block's size limit.
pub const MAX_HEADER_BYTES: usize = 256 * 1024;
/// Header fields in one message.
pub const MAX_HEADER_FIELDS: usize = 1000;
/// Capacity [`strip_our_results`] leaves for the fields prepended to its output.
pub const PREPEND_ROOM: usize = 16 * 1024;
/// All of SPF, DKIM, ARC and DMARC for one message. Past it the message is deferred (`451`).
pub const AUTH_TIMEOUT: Duration = Duration::from_secs(30);
/// `DKIM-Signature` fields verified (the newest first is the order they appear in); the rest
/// are ignored, so one message can't make us look up a thousand keys.
pub const MAX_DKIM_SIGNATURES: usize = 8;
/// ARC sets beyond this aren't verified at all (no override, `arc=none`): each set costs lookups.
pub const MAX_ARC_SETS: usize = 10;

/// What happens to the message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Accept,
    /// `550 5.7.1` with this text.
    Reject(&'static str),
    /// `451 4.7.0` with this text: the sender tries again later.
    Defer(&'static str),
}

/// What a mailbox's mail server is told of the sender's domain, in one word (`X-Jkbase-Auth`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthWord {
    /// DMARC passed.
    Pass,
    /// DMARC failed, and the domain's policy asks for such mail to be set apart (`quarantine`):
    /// it goes to Junk. A domain that only watches (`p=none`) isn't acted on.
    Fail,
    /// Anything else.
    None,
}

impl AuthWord {
    pub fn as_str(self) -> &'static str {
        match self {
            AuthWord::Pass => "pass",
            AuthWord::Fail => "fail",
            AuthWord::None => "none",
        }
    }

    fn of(policy: Policy, result: &DmarcResult, trusted_arc: bool) -> Self {
        match result {
            DmarcResult::Pass => AuthWord::Pass,
            DmarcResult::Fail(_)
                if !trusted_arc && matches!(policy, Policy::Quarantine | Policy::Reject) =>
            {
                AuthWord::Fail
            }
            _ => AuthWord::None,
        }
    }
}

/// What authentication concluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthOutcome {
    /// The `Authentication-Results` value (after `Authentication-Results: `), folded with
    /// `CRLF TAB` between results. [`unfold`] gives the one-line form.
    pub results: String,
    pub word: AuthWord,
    pub verdict: Verdict,
}

#[async_trait]
pub trait Authenticator: Send + Sync {
    async fn check(&self, ip: IpAddr, helo: &str, mail_from: &str, message: &[u8]) -> AuthOutcome;
}

/// The header block: everything before the first empty line (the whole message if there's none).
fn header_block(message: &[u8]) -> &[u8] {
    if message.starts_with(b"\r\n") {
        return &[];
    }
    match message.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(i) => &message[..i + 2],
        None => message,
    }
}

/// Header limits: `Err` names the one exceeded.
pub fn check_headers(message: &[u8]) -> Result<(), &'static str> {
    let block = header_block(message);
    if block.len() > MAX_HEADER_BYTES {
        return Err("header block too large");
    }
    let fields = block
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty() && !matches!(l[0], b' ' | b'\t' | b'\r'))
        .count();
    if fields > MAX_HEADER_FIELDS {
        return Err("too many header fields");
    }
    Ok(())
}

/// The authserv-id of an `Authentication-Results` value: its first token, comments skipped.
fn authserv_id(value: &[u8]) -> String {
    let mut out = String::new();
    let mut depth = 0u32;
    for &b in value {
        match b {
            b'(' => depth += 1,
            b')' if depth > 0 => depth -= 1,
            _ if depth > 0 => {}
            b' ' | b'\t' | b'\r' | b'\n' if out.is_empty() => {}
            b';' | b' ' | b'\t' | b'\r' | b'\n' => break,
            _ => out.push(b as char),
        }
    }
    // A quoted-string or a trailing root dot is the same id to a reader that normalises it.
    out.trim_matches('"').trim_end_matches('.').to_string()
}

/// Whether a DMARC result that couldn't finish (DNS trouble) should defer: only when it could
/// have rejected, i.e. the record is unknown or says `p=reject`, and no trusted seal overrides
/// it. A known `p=none` or `p=quarantine` accepts, as a definite fail would.
fn defers(dmarc: &mail_auth::DmarcOutput, trusted_arc: bool) -> bool {
    matches!(dmarc.result(), DmarcResult::TempError(_))
        && !trusted_arc
        && (dmarc.dmarc_record().is_none() || dmarc.policy() == Policy::Reject)
}

/// The one author domain (lowercase, no trailing dot) of a message with exactly one `From`
/// field whose mailboxes all share a domain; `None` otherwise.
pub fn author_domain(msg: &AuthenticatedMessage<'_>) -> Option<String> {
    let fields = msg
        .headers
        .iter()
        .filter(|(name, _)| name.trim_ascii().eq_ignore_ascii_case(b"From"))
        .count();
    if fields != 1 {
        return None;
    }
    let mut domain: Option<String> = None;
    for addr in &msg.from {
        // As an A-label, the form mail-auth compares in: `bücher.example` and its
        // `xn--bcher-kva.example` are one domain, not two.
        let d = mail_auth::common::to_a_label(addr.rsplit_once('@')?.1.trim_end_matches('.'))
            .to_ascii_lowercase();
        if d.is_empty() || domain.as_ref().is_some_and(|x| *x != d) {
            return None;
        }
        domain = Some(d);
    }
    domain
}

/// The header fields, each its line plus continuation lines, and what follows the header block.
pub(super) fn split_fields(message: &[u8]) -> (Vec<&[u8]>, &[u8]) {
    let (head, rest) = message.split_at(header_block(message).len());
    let mut fields: Vec<&[u8]> = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < head.len() {
        let end = head[i..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .map_or(head.len(), |p| i + p + 2);
        let next_is_cont = head.get(end).is_some_and(|&b| b == b' ' || b == b'\t');
        if !next_is_cont {
            fields.push(&head[start..end]);
            start = end;
        }
        i = end;
    }
    if start < head.len() {
        fields.push(&head[start..]);
    }
    (fields, rest)
}

/// Remove every `Authentication-Results` field whose authserv-id is `ours` (case-insensitive),
/// with its continuation lines. Everything else, body included, is kept byte for byte.
pub fn strip_our_results(message: &[u8], ours: &str) -> Vec<u8> {
    let (fields, rest) = split_fields(message);
    // Room for the `Received` and `Authentication-Results` fields the caller puts in front.
    let mut out = Vec::with_capacity(message.len() + PREPEND_ROOM);
    for f in fields {
        let forged = f.iter().position(|&b| b == b':').is_some_and(|c| {
            f[..c]
                .trim_ascii()
                .eq_ignore_ascii_case(b"Authentication-Results")
                && authserv_id(&f[c + 1..]).eq_ignore_ascii_case(ours)
        });
        if !forged {
            out.extend_from_slice(f);
        }
    }
    out.extend_from_slice(rest);
    out
}

/// Replace control characters so a value can only be the header text we meant. `CRLF TAB`
/// folds (the only line breaks we write) are kept when `keep_folds`.
fn sanitize(value: &str, keep_folds: bool) -> String {
    value
        .split("\r\n\t")
        .map(|part| {
            part.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(if keep_folds { "\r\n\t" } else { " " })
}

/// The one-line form of a folded results value.
pub fn unfold(value: &str) -> String {
    sanitize(value, false)
}

/// DMARC rejects: the policy is `reject`, the result is a definite fail (not a DNS error), and
/// no trusted ARC chain vouches for it.
pub fn dmarc_rejects(policy: Policy, result: &DmarcResult, trusted_arc: bool) -> bool {
    policy == Policy::Reject && matches!(result, DmarcResult::Fail(_)) && !trusted_arc
}

/// The `mail-auth` verifier.
pub struct MailAuthenticator {
    inner: MessageAuthenticator,
    /// Our authserv-id and SPF `r` host: `mx.{domain}`.
    hostname: String,
    /// ARC sealers (`d=` of the newest `ARC-Seal`) whose passing chain overrides a DMARC reject.
    trusted_sealers: Vec<String>,
}

impl MailAuthenticator {
    pub fn new(
        inner: MessageAuthenticator,
        hostname: impl Into<String>,
        trusted_sealers: Vec<String>,
    ) -> Self {
        Self {
            inner,
            hostname: hostname.into(),
            trusted_sealers: trusted_sealers
                .into_iter()
                .map(|s| s.trim_end_matches('.').to_ascii_lowercase())
                .collect(),
        }
    }

    async fn verify(&self, ip: IpAddr, helo: &str, mail_from: &str, raw: &[u8]) -> AuthOutcome {
        let host = self.hostname.as_str();
        let no_author = |results| AuthOutcome {
            results,
            word: AuthWord::None,
            verdict: Verdict::Reject("message must have one From field with one domain"),
        };
        let Some(mut msg) = AuthenticatedMessage::parse(raw) else {
            return no_author(format!("{host}; none"));
        };
        if author_domain(&msg).is_none() {
            return no_author(format!("{host}; dmarc=permerror (author)"));
        }
        msg.dkim_headers.truncate(MAX_DKIM_SIGNATURES);
        if msg.as_headers.len() > MAX_ARC_SETS {
            msg.ams_headers.clear();
            msg.as_headers.clear();
            msg.aar_headers.clear();
        }
        let dkim = self.inner.verify_dkim(&msg).await;
        let arc = self.inner.verify_arc(&msg).await;
        let spf = self
            .inner
            .verify_spf(SpfParameters::verify(ip, helo, host, mail_from))
            .await;
        let spf_domain = mail_from.rsplit_once('@').map_or(helo, |(_, d)| d);
        let dmarc = self
            .inner
            .verify_dmarc(mail_auth::dmarc::verify::DmarcParameters::new(
                &msg, &dkim, spf_domain, &spf,
            ))
            .await;
        let trusted_arc = *arc.result() == DkimResult::Pass
            && arc.sets().last().is_some_and(|s| {
                let d = s.seal.header.d.trim_end_matches('.').to_ascii_lowercase();
                self.trusted_sealers.contains(&d)
            });
        let ar = AuthenticationResults::new(host)
            .with_dkim_results(&dkim, msg.from())
            .with_spf_mailfrom_result(&spf, ip, mail_from, helo)
            .with_arc_result(&arc, ip)
            .with_dmarc_result(&dmarc);
        let verdict = if dmarc_rejects(dmarc.policy(), &dmarc.result(), trusted_arc) {
            Verdict::Reject("rejected by the sender domain's DMARC policy")
        } else if defers(&dmarc, trusted_arc) {
            Verdict::Defer("the sender domain's DMARC check could not finish; try later")
        } else {
            Verdict::Accept
        };
        AuthOutcome {
            results: sanitize(&ar.to_string(), true),
            word: AuthWord::of(dmarc.policy(), &dmarc.result(), trusted_arc),
            verdict,
        }
    }
}

#[async_trait]
impl Authenticator for MailAuthenticator {
    async fn check(&self, ip: IpAddr, helo: &str, mail_from: &str, message: &[u8]) -> AuthOutcome {
        match tokio::time::timeout(AUTH_TIMEOUT, self.verify(ip, helo, mail_from, message)).await {
            Ok(o) => o,
            Err(_) => AuthOutcome {
                results: format!("{}; auth=temperror (timeout)", self.hostname),
                word: AuthWord::None,
                verdict: Verdict::Defer("sender authentication timed out; try later"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OURS: &str = "mx.jkbase.example";

    #[test]
    fn strips_only_our_authserv_id() {
        let m = b"Authentication-Results: MX.jkbase.example; dkim=pass\r\n\
            Subject: hi\r\n\
            Authentication-Results: (comment) mx.jkbase.example;\r\n\tdkim=pass header.d=bank\r\n\
            Authentication-Results: other.example; spf=pass\r\n\
            authentication-results :mx.jkbase.example ; none\r\n\
            X-Note: Authentication-Results: mx.jkbase.example; dkim=pass\r\n\
            \r\n\
            Authentication-Results: mx.jkbase.example; in the body stays\r\n";
        let out = String::from_utf8(strip_our_results(m, OURS)).unwrap();
        assert_eq!(
            out,
            "Subject: hi\r\n\
             Authentication-Results: other.example; spf=pass\r\n\
             X-Note: Authentication-Results: mx.jkbase.example; dkim=pass\r\n\
             \r\n\
             Authentication-Results: mx.jkbase.example; in the body stays\r\n"
        );
    }

    #[test]
    fn a_quoted_or_rooted_id_is_ours_too() {
        let m = b"Authentication-Results: \"mx.jkbase.example\"; dkim=pass\r\n\
            Authentication-Results: mx.jkbase.example.; dkim=pass\r\n\
            Subject: s\r\n\r\nb\r\n";
        assert_eq!(strip_our_results(m, OURS), b"Subject: s\r\n\r\nb\r\n");
    }

    #[test]
    fn one_from_field_with_one_domain() {
        let one = |raw: &[u8]| author_domain(&AuthenticatedMessage::parse(raw).unwrap());
        assert_eq!(
            one(b"From: A <a@Bank.example.>\r\nSubject: s\r\n\r\nb\r\n").as_deref(),
            Some("bank.example")
        );
        assert_eq!(
            one(b"From: a@bank.example, b@BANK.example\r\n\r\nb\r\n").as_deref(),
            Some("bank.example"),
            "two mailboxes, one domain"
        );
        assert_eq!(
            one("From: a@bücher.example, b@xn--bcher-kva.example\r\n\r\nb\r\n".as_bytes())
                .as_deref(),
            Some("xn--bcher-kva.example"),
            "a U-label and its A-label are one domain"
        );
        for bad in [
            &b"From: ceo@bank.example\r\nFrom: x@evil.example\r\n\r\nb\r\n"[..],
            b"From: ceo@bank.example\r\nfrom: ceo@bank.example\r\n\r\nb\r\n",
            b"From: ceo@bank.example, x@evil.example\r\n\r\nb\r\n",
            b"Subject: no author\r\n\r\nb\r\n",
            b"From: undisclosed\r\n\r\nb\r\n",
        ] {
            assert_eq!(one(bad), None, "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn a_lookalike_id_is_kept() {
        let m = b"Authentication-Results: mx.jkbase.example.evil; dkim=pass\r\n\r\nb\r\n";
        assert_eq!(strip_our_results(m, OURS), m.to_vec());
    }

    #[test]
    fn header_limits() {
        assert!(check_headers(b"A: b\r\n\r\nbody\r\n").is_ok());
        let mut many = Vec::new();
        for i in 0..=MAX_HEADER_FIELDS {
            many.extend_from_slice(format!("X-{i}: v\r\n").as_bytes());
        }
        many.extend_from_slice(b"\r\nbody\r\n");
        assert_eq!(check_headers(&many), Err("too many header fields"));
        // Continuation lines are one field.
        let folded = [
            b"Subject: a\r\n".to_vec(),
            b" b\r\n".repeat(2000),
            b"\r\n".to_vec(),
        ]
        .concat();
        assert!(check_headers(&folded).is_ok());
        let big = [
            b"Subject: ".to_vec(),
            vec![b'a'; MAX_HEADER_BYTES],
            b"\r\n\r\n".to_vec(),
        ]
        .concat();
        assert_eq!(check_headers(&big), Err("header block too large"));
        // A big body is not a big header.
        let body = [b"A: b\r\n\r\n".to_vec(), vec![b'a'; MAX_HEADER_BYTES * 2]].concat();
        assert!(check_headers(&body).is_ok());
    }

    #[test]
    fn dmarc_decision() {
        let fail = DmarcResult::Fail(mail_auth::Error::NotAligned);
        assert!(dmarc_rejects(Policy::Reject, &fail, false));
        assert!(
            !dmarc_rejects(Policy::Reject, &fail, true),
            "trusted ARC overrides"
        );
        assert!(!dmarc_rejects(Policy::Quarantine, &fail, false));
        assert!(!dmarc_rejects(Policy::Reject, &DmarcResult::Pass, false));
        let temp = DmarcResult::TempError(mail_auth::Error::Io("dns".into()));
        assert!(
            !dmarc_rejects(Policy::Reject, &temp, false),
            "DNS trouble never rejects"
        );
    }

    #[test]
    fn the_word_is_fail_only_where_the_domain_asks_for_it() {
        let fail = DmarcResult::Fail(mail_auth::Error::NotAligned);
        let temp = DmarcResult::TempError(mail_auth::Error::Io("dns".into()));
        for (policy, result, arc, want) in [
            (Policy::Quarantine, &DmarcResult::Pass, false, "pass"),
            (Policy::Quarantine, &fail, false, "fail"),
            (Policy::Quarantine, &fail, true, "none"),
            (Policy::Reject, &fail, false, "fail"),
            (Policy::None, &fail, false, "none"),
            (Policy::Quarantine, &temp, false, "none"),
            (Policy::None, &DmarcResult::None, false, "none"),
        ] {
            assert_eq!(
                AuthWord::of(policy, result, arc).as_str(),
                want,
                "{policy:?} {result:?}"
            );
        }
    }

    #[test]
    fn dns_trouble_defers_only_where_it_could_reject() {
        use mail_auth::common::parse::TxtRecordParser;
        let temp = || DmarcResult::TempError(mail_auth::Error::Io("dns".into()));
        let unknown = mail_auth::DmarcOutput::default().with_dkim_result(temp());
        assert!(
            defers(&unknown, false),
            "no record read: it might say reject"
        );
        assert!(
            !defers(&unknown, true),
            "a trusted seal overrides reject anyway"
        );
        let none = mail_auth::dmarc::Dmarc::parse(b"v=DMARC1; p=none").unwrap();
        let known = mail_auth::DmarcOutput::default()
            .with_dkim_result(temp())
            .with_record(std::sync::Arc::new(none));
        assert!(!defers(&known, false), "a known p=none accepts");
        assert!(!defers(&mail_auth::DmarcOutput::default(), false));
    }

    #[test]
    fn results_stay_header_text() {
        assert_eq!(
            sanitize("mx; dkim=pass\r\n\tspf=fail\nX-Evil: 1", true),
            "mx; dkim=pass\r\n\tspf=fail X-Evil: 1"
        );
        assert_eq!(unfold("mx;\r\n\tdkim=pass"), "mx; dkim=pass");
    }

    /// A line of blanks goes on from the field before it, here and at mail-auth: it hides no author.
    #[test]
    fn a_blank_continuation_hides_no_second_author() {
        for blank in [" \r\n", "\t\r\n", " \r\n \r\n"] {
            let m = format!("From: a@evil.example\r\n{blank}From: b@bank.example\r\n\r\nx");
            let parsed = AuthenticatedMessage::parse(m.as_bytes()).unwrap();
            assert_eq!(author_domain(&parsed), None, "{blank:?}");
        }
    }
}

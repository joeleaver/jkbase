//! Inbound authentication (design §4(h)) and the header work around it (§4(b)).
//!
//! - [`check_headers`]: header-block size and field-count limits.
//! - [`strip_our_results`]: any `Authentication-Results` carrying our authserv-id is removed
//!   before ours goes on (RFC 8601 §5), so a sender can't hand a tenant a forged `dkim=pass`.
//! - [`MailAuthenticator`]: SPF, DKIM, DMARC and ARC with `mail-auth`. None of it parses MIME
//!   (P0-MAIL-4): DKIM and ARC need the header fields and a canonical body hash, nothing more.
//! - [`dmarc_rejects`]: DMARC `p=reject` failing → `550` at end of DATA, unless an ARC chain that
//!   validates was last sealed by a sealer we trust (a mailing list or forwarder we name).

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
/// All of SPF, DKIM, ARC and DMARC for one message. Past it, what isn't known is `temperror`.
pub const AUTH_TIMEOUT: Duration = Duration::from_secs(30);

/// What authentication concluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthOutcome {
    /// The `Authentication-Results` value (after `Authentication-Results: `), folded with
    /// `CRLF TAB` between results. [`unfold`] gives the one-line form.
    pub results: String,
    /// DMARC says reject and nothing overrides it.
    pub reject: bool,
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
    out
}

/// Remove every `Authentication-Results` field whose authserv-id is `ours` (case-insensitive),
/// with its continuation lines. Everything else, body included, is kept byte for byte.
pub fn strip_our_results(message: &[u8], ours: &str) -> Vec<u8> {
    let block_len = header_block(message).len();
    let (head, rest) = message.split_at(block_len);
    // Split the header block into fields (a field is its line plus continuation lines).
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
        let Some(msg) = AuthenticatedMessage::parse(raw) else {
            return AuthOutcome {
                results: format!("{host}; none"),
                reject: false,
            };
        };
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
        AuthOutcome {
            results: sanitize(&ar.to_string(), true),
            reject: dmarc_rejects(dmarc.policy(), &dmarc.result(), trusted_arc),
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
                reject: false,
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
    fn results_stay_header_text() {
        assert_eq!(
            sanitize("mx; dkim=pass\r\n\tspf=fail\nX-Evil: 1", true),
            "mx; dkim=pass\r\n\tspf=fail X-Evil: 1"
        );
        assert_eq!(unfold("mx;\r\n\tdkim=pass"), "mx; dkim=pass");
    }
}

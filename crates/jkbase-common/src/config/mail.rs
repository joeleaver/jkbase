//! `[mail.*]` — managed mail for this project's app (docs/managed-mail-design.md §4(g)).
//!
//! ```toml
//! [mail.inbound]
//! route = "/_jkbase/mail"                      # path on this project's app the host POSTs to
//! recipients = ["support", "hello", "reply+*"] # local parts accepted; "*" = catch-all
//! ```
//!
//! Domains aren't here: they're managed like custom domains, because they need DNS proof. The
//! host bakes the validated section into the deployment's `_mail.json` sidecar, and the inbound
//! MX reads it back from the *live* deployment at RCPT time, so a rollback rolls the rules back
//! too. The tenant never authors the sidecar (`_`-prefixed staged entries are host-only).
//!
//! `route` is a plain absolute path, always dispatched to the project's own app (P0-MAIL-7),
//! never a URL: no scheme, host, query, fragment, `.`/`..` segment, empty segment or
//! percent-encoding (so no encoded separator can turn it into another path downstream).

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// Most recipient patterns one project may list.
pub const MAX_RECIPIENT_PATTERNS: usize = 50;
/// RFC 5321 §4.5.3.1.1: a local part is at most 64 octets.
pub const MAX_LOCAL_PART: usize = 64;
/// Longest `route`.
pub const MAX_ROUTE: usize = 256;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailConfig {
    /// `[mail.inbound]`: mail to the project's mail domains, POSTed to its app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound: Option<MailInboundConfig>,
    /// `[mail.events]`: outbound delivery events, POSTed to the app. Parsed so a typo is
    /// caught, but refused at deploy until the events webhook exists (a section that silently
    /// does nothing would be worse than a clear refusal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<MailEventsConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailInboundConfig {
    pub route: String,
    /// Accepted local parts, matched case-insensitively against the whole local part: an exact
    /// name, a prefix ending in `*` (`reply+*`), or `*` alone (catch-all).
    pub recipients: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailEventsConfig {
    pub route: String,
}

impl MailConfig {
    /// Deploy preflight. `events` is refused until it is delivered.
    pub fn validate(&self) -> Result<()> {
        if let Some(i) = &self.inbound {
            i.validate()?;
        }
        if let Some(e) = &self.events {
            validate_route(&e.route)?;
            bail!("[mail.events] isn't available yet: only [mail.inbound] is delivered");
        }
        Ok(())
    }

    /// The `_mail.json` sidecar: the validated section, recipients folded, or `None` when there's
    /// nothing to deliver.
    pub fn sidecar_json(&self) -> Option<String> {
        let inbound = self.inbound.as_ref()?;
        let folded = MailConfig {
            inbound: Some(MailInboundConfig {
                route: inbound.route.clone(),
                recipients: inbound.recipients.iter().map(|r| fold_local(r)).collect(),
            }),
            events: None,
        };
        serde_json::to_string_pretty(&folded).ok()
    }

    /// Read a sidecar back (host side), re-validated: a sidecar that doesn't validate delivers
    /// nothing rather than something the preflight never allowed.
    pub fn from_sidecar(bytes: &[u8]) -> Option<MailConfig> {
        let c: MailConfig = serde_json::from_slice(bytes).ok()?;
        c.inbound.as_ref()?.validate().ok()?;
        Some(c)
    }
}

impl MailInboundConfig {
    pub fn validate(&self) -> Result<()> {
        validate_route(&self.route)?;
        if self.recipients.is_empty() {
            bail!("[mail.inbound] recipients: list at least one local part (or \"*\")");
        }
        if self.recipients.len() > MAX_RECIPIENT_PATTERNS {
            bail!("[mail.inbound] recipients: at most {MAX_RECIPIENT_PATTERNS} entries");
        }
        let mut seen = std::collections::HashSet::new();
        for r in &self.recipients {
            validate_pattern(r)?;
            if !seen.insert(fold_local(r)) {
                bail!("[mail.inbound] recipients: {r:?} is listed twice");
            }
        }
        Ok(())
    }

    /// Whether `local` (a recipient's local part, as received) is accepted.
    pub fn accepts(&self, local: &str) -> bool {
        let local = fold_local(local);
        self.recipients.iter().any(|p| {
            let p = fold_local(p);
            match p.strip_suffix('*') {
                Some(prefix) => local.starts_with(prefix),
                None => local == p,
            }
        })
    }
}

/// Local parts compare case-insensitively (what every mailbox provider does; RFC 5321 lets the
/// receiving domain choose). Unicode lowercase, so an SMTPUTF8 local part folds too.
pub fn fold_local(s: &str) -> String {
    s.to_lowercase()
}

fn validate_route(route: &str) -> Result<()> {
    let bad = |why: &str| bail!("[mail] route {route:?}: {why}");
    if !route.starts_with('/') {
        return bad("must be an absolute path starting with '/'");
    }
    if route.len() > MAX_ROUTE {
        return bad("too long");
    }
    if !route
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~'))
    {
        return bad("only letters, digits, '/', '-', '_', '.' and '~' are allowed");
    }
    if route.len() > 1 {
        for seg in route[1..].split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return bad("no empty, '.' or '..' segments");
            }
        }
    }
    Ok(())
}

/// A pattern is `*`, or a dot-atom-ish local part (RFC 5322 atext and dots, or any non-ASCII
/// UTF-8 for SMTPUTF8) optionally ending in `*`. Quoted local parts aren't supported.
fn validate_pattern(p: &str) -> Result<()> {
    let bad = |why: &str| bail!("[mail.inbound] recipient {p:?}: {why}");
    if p == "*" {
        return Ok(());
    }
    let body = p.strip_suffix('*').unwrap_or(p);
    if body.is_empty() {
        return bad("empty");
    }
    if body.contains('*') {
        return bad("'*' is allowed only at the end");
    }
    if body.len() > MAX_LOCAL_PART {
        return bad("a local part is at most 64 octets");
    }
    if !body.chars().all(is_local_char) {
        return bad("not a valid local part (no '@', spaces, quotes or controls)");
    }
    Ok(())
}

/// RFC 5322 `atext` plus `.`, or any non-ASCII character (RFC 6531 `UTF8-non-ascii`).
pub fn is_local_char(c: char) -> bool {
    if !c.is_ascii() {
        return !c.is_control();
    }
    c.is_ascii_alphanumeric() || "!#$%&'*+-/=?^_`{|}~.".contains(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inbound(route: &str, recipients: &[&str]) -> MailInboundConfig {
        MailInboundConfig {
            route: route.into(),
            recipients: recipients.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn routes_are_plain_absolute_paths() {
        for ok in ["/", "/_jkbase/mail", "/a/b-c_d.e~f"] {
            assert!(validate_route(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "_jkbase/mail",
            "http://x/y",
            "//evil.example/x",
            "/a//b",
            "/a/../b",
            "/a/./b",
            "/a/",
            "/a?b=1",
            "/a#f",
            "/a%2fb",
            "/a\\b",
            "/a b",
            "/ä",
        ] {
            assert!(validate_route(bad).is_err(), "{bad}");
        }
        assert!(validate_route(&format!("/{}", "a".repeat(MAX_ROUTE))).is_err());
    }

    #[test]
    fn patterns_and_matching() {
        let c = inbound("/m", &["Support", "reply+*", "Ünï"]);
        c.validate().unwrap();
        assert!(c.accepts("support"));
        assert!(c.accepts("SUPPORT"));
        assert!(!c.accepts("support2"));
        assert!(c.accepts("reply+abc"));
        assert!(c.accepts("Reply+"));
        assert!(!c.accepts("reply"));
        assert!(c.accepts("ünï"));
        let all = inbound("/m", &["*"]);
        all.validate().unwrap();
        assert!(all.accepts("anything.at+all"));
        for bad in [
            "",
            "a*b",
            "**",
            "a@b",
            "a b",
            "\"q\"",
            "a\u{7}",
            &"x".repeat(65),
        ] {
            assert!(inbound("/m", &[bad]).validate().is_err(), "{bad:?}");
        }
        assert!(inbound("/m", &[]).validate().is_err());
        assert!(
            inbound("/m", &["a", "A"]).validate().is_err(),
            "duplicate after folding"
        );
        let many: Vec<String> = (0..=MAX_RECIPIENT_PATTERNS)
            .map(|i| format!("u{i}"))
            .collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(inbound("/m", &many).validate().is_err());
    }

    #[test]
    fn events_are_refused_until_delivered() {
        let c = MailConfig {
            inbound: None,
            events: Some(MailEventsConfig { route: "/e".into() }),
        };
        assert!(c.validate().is_err());
    }

    #[test]
    fn sidecar_round_trips_and_revalidates() {
        let c = MailConfig {
            inbound: Some(inbound("/_jkbase/mail", &["Support"])),
            events: None,
        };
        let j = c.sidecar_json().unwrap();
        let back = MailConfig::from_sidecar(j.as_bytes()).unwrap();
        assert_eq!(back.inbound.unwrap().recipients, vec!["support"]);
        assert!(MailConfig::default().sidecar_json().is_none());
        let forged = r#"{"inbound":{"route":"http://evil/","recipients":["*"]}}"#;
        assert!(MailConfig::from_sidecar(forged.as_bytes()).is_none());
        assert!(
            MailConfig::from_sidecar(
                b"{\"inbound\":{\"route\":\"/m\",\"recipients\":[\"*\"],\"x\":1}}"
            )
            .is_none()
        );
    }

    #[test]
    fn toml_shape() {
        let c: MailConfig = toml::from_str(
            "[inbound]\nroute = \"/_jkbase/mail\"\nrecipients = [\"support\", \"reply+*\"]\n",
        )
        .unwrap();
        c.validate().unwrap();
        assert!(
            toml::from_str::<MailConfig>("[inbound]\nroute=\"/m\"\nrecipients=[\"a\"]\nextra=1\n")
                .is_err()
        );
    }
}

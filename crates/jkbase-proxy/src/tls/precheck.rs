//! Free DNS pre-order checks for tenant certs (delegation CNAME, RFC 8659 CAA), run
//! before any ACME call so a doomed order never spends the shared account's budget.

use anyhow::Result;
use jkbase_common::routing::normalize_host;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Deadline for a tenant order's WHOLE pre-check (every lookup, the CAA climb included):
/// per-lookup timeouts alone would let a deep name whose nameservers answer slowly and
/// empty hold a reconcile slot for minutes. Expiry is transient (no strike).
pub(super) const PRECHECK_DEADLINE: Duration = Duration::from_secs(15);
/// The CAA identity of the CA we order from (Let's Encrypt, prod and staging alike).
pub(super) const ACME_CA_IDENTITY: &str = "letsencrypt.org";

/// `(fqdn, "CNAME" | "CAA")` → the answers' data. `Ok` is an authoritative answer
/// (possibly empty); `Err` is a failed lookup — never read as "record absent", or a
/// resolver outage would count against tenants' give-up budgets. The server wires this to
/// the SAME resolver control's `verify` uses, so "verified" and "still delegated" agree.
pub type DnsLookup = Arc<
    dyn Fn(String, &'static str) -> Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send>>
        + Send
        + Sync,
>;

/// Upper bound on one pre-order DNS lookup, whatever [`DnsLookup`] is plugged in: the
/// custom-host pass is serial and shares a loop with the platform certs' renewal, so a
/// hung resolver must cost one host a transient failure, never wedge the loop.
const DNS_PRECHECK_TIMEOUT: Duration = Duration::from_secs(10);

async fn lookup(l: &DnsLookup, name: String, rtype: &'static str) -> Result<Vec<String>> {
    tokio::time::timeout(DNS_PRECHECK_TIMEOUT, l(name.clone(), rtype))
        .await
        .map_err(|_| anyhow::anyhow!("DNS lookup of {name} {rtype} timed out"))?
}

/// Why a pre-order check stopped an order. Only [`Precheck::Tenant`] — DNS positively
/// answered and the tenant's records are wrong — counts toward give-up; a failed lookup
/// says nothing about the tenant and only backs the host off.
pub(super) enum Precheck {
    Tenant(anyhow::Error),
    Transient(anyhow::Error),
}

impl From<anyhow::Error> for Precheck {
    /// `?` on a lookup: a failed lookup is transient.
    fn from(e: anyhow::Error) -> Self {
        Precheck::Transient(e)
    }
}

/// Whether `_acme-challenge.<base>` currently CNAMEs to exactly `challenge_name`.
/// `Err` = the lookup failed (no verdict).
pub(super) async fn delegation_in_place(
    l: &DnsLookup,
    base: &str,
    challenge_name: &str,
) -> Result<bool> {
    let want = normalize_host(challenge_name);
    Ok(lookup(l, format!("_acme-challenge.{base}"), "CNAME")
        .await?
        .iter()
        .any(|t| normalize_host(t.trim()) == want))
}

/// RFC 8659 CAA pre-check: does DNS let [`ACME_CA_IDENTITY`] issue for `name` (a host,
/// or the base of a wildcard)? Climbs from `name` towards the root and judges the FIRST
/// non-empty CAA set; no set anywhere = allowed. Refusing here costs nothing, whereas an
/// order a CAA record forbids fails at the CA AND spends the shared account's budget.
pub(super) async fn caa_permits(l: &DnsLookup, name: &str, wildcard: bool) -> Result<bool> {
    let mut n = name.to_string();
    loop {
        let set = lookup(l, n.clone(), "CAA").await?;
        if !set.is_empty() {
            return Ok(caa_set_permits(&set, wildcard));
        }
        match n.split_once('.') {
            Some((_, rest)) if rest.contains('.') => n = rest.to_string(),
            _ => return Ok(true),
        }
    }
}

/// Judge one CAA RRset (presentation format, `flags tag "value"`). A wildcard uses the
/// `issuewild` entries if there are any, else `issue`. No relevant entries = allowed; an
/// unparseable record (e.g. RFC 3597 `\#` form) is ignored rather than trusted to deny.
fn caa_set_permits(records: &[String], wildcard: bool) -> bool {
    let parsed: Vec<(String, String)> = records
        .iter()
        .filter_map(|r| {
            let mut it = r.trim().splitn(3, char::is_whitespace);
            it.next()?.parse::<u8>().ok()?;
            let tag = it.next()?.to_ascii_lowercase();
            let value = it.next().unwrap_or("").trim().trim_matches('"').to_string();
            Some((tag, value))
        })
        .collect();
    let values = |tag: &str| -> Vec<&String> {
        parsed
            .iter()
            .filter(|(t, _)| t == tag)
            .map(|(_, v)| v)
            .collect()
    };
    let wild = values("issuewild");
    let relevant = if wildcard && !wild.is_empty() {
        wild
    } else {
        values("issue")
    };
    relevant.is_empty()
        || relevant.iter().any(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
                == ACME_CA_IDENTITY
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A DNS table: `(name, rtype)` → answers.
    fn dns(table: &[(&str, &str, &[&str])]) -> DnsLookup {
        let table: HashMap<(String, String), Vec<String>> = table
            .iter()
            .map(|(n, t, a)| {
                (
                    (n.to_string(), t.to_string()),
                    a.iter().map(|x| x.to_string()).collect(),
                )
            })
            .collect();
        Arc::new(move |name, rtype| {
            let a = table
                .get(&(name, rtype.to_string()))
                .cloned()
                .unwrap_or_default();
            Box::pin(async move { Ok(a) })
        })
    }

    #[tokio::test]
    async fn pre_order_check_requires_the_exact_delegation_cname() {
        let want = "ab12._acme-delegation.jkbase.app";
        let at = |targets: &[&str]| {
            let t: Vec<&str> = targets.to_vec();
            dns(&[("_acme-challenge.play.develup.win", "CNAME", &t)])
        };
        assert!(
            delegation_in_place(
                &at(&["AB12._acme-delegation.jkbase.app."]),
                "play.develup.win",
                want
            )
            .await
            .unwrap()
        );
        // Removed, or pointed elsewhere (e.g. another domain's label): no order.
        assert!(
            !delegation_in_place(&at(&[]), "play.develup.win", want)
                .await
                .unwrap()
        );
        assert!(
            !delegation_in_place(
                &at(&["ffff._acme-delegation.jkbase.app."]),
                "play.develup.win",
                want
            )
            .await
            .unwrap()
        );
    }

    /// Review a4: a CAA `issue ";"` passes the CNAME check but fails EVERY order at the
    /// CA. It is now refused before any order (and before any budget is charged).
    #[tokio::test]
    async fn caa_pre_check_follows_rfc8659() {
        let none = dns(&[]);
        assert!(caa_permits(&none, "n1.attacker.com", true).await.unwrap());
        // Forbid-all at the base, or at an ancestor (tree climbing).
        let forbid = dns(&[("n1.attacker.com", "CAA", &["0 issue \";\""])]);
        assert!(!caa_permits(&forbid, "n1.attacker.com", true).await.unwrap());
        let parent = dns(&[("attacker.com", "CAA", &["0 issue \"digicert.com\""])]);
        assert!(
            !caa_permits(&parent, "n1.attacker.com", false)
                .await
                .unwrap()
        );
        // The closest set wins, even if an ancestor would forbid.
        let closest = dns(&[
            ("n1.attacker.com", "CAA", &["0 issue \"letsencrypt.org\""]),
            ("attacker.com", "CAA", &["0 issue \";\""]),
        ]);
        assert!(
            caa_permits(&closest, "n1.attacker.com", false)
                .await
                .unwrap()
        );
        // Wildcards read `issuewild` when present, else `issue`.
        let split = dns(&[(
            "b.example.com",
            "CAA",
            &[
                "0 issue \"letsencrypt.org\"",
                "0 issuewild \";\"",
                "0 iodef \"mailto:x@example.com\"",
            ],
        )]);
        assert!(caa_permits(&split, "b.example.com", false).await.unwrap());
        assert!(!caa_permits(&split, "b.example.com", true).await.unwrap());
        // Parameters after `;`, case, and iodef-only sets.
        assert!(caa_set_permits(
            &["128 issue \"LetsEncrypt.org; accounturi=x\"".to_string()],
            true
        ));
        assert!(caa_set_permits(
            &["0 iodef \"mailto:x@y\"".to_string()],
            true
        ));
        // Unparseable (RFC 3597) records are ignored, not trusted to deny.
        assert!(caa_set_permits(&["\\# 5 0005697373".to_string()], false));
    }

    /// A failed or hung lookup is no verdict: it surfaces as `Err` (→ transient), never
    /// as "no CNAME" / "no CAA".
    #[tokio::test(start_paused = true)]
    async fn failed_or_hung_lookups_are_errors_not_answers() {
        let failing: DnsLookup =
            Arc::new(|_, _| Box::pin(async { Err(anyhow::anyhow!("SERVFAIL")) }));
        assert!(
            delegation_in_place(&failing, "b.example.com", "x.z.jkbase.app")
                .await
                .is_err()
        );
        assert!(caa_permits(&failing, "b.example.com", true).await.is_err());
        let hung: DnsLookup = Arc::new(|_, _| Box::pin(std::future::pending()));
        assert!(
            delegation_in_place(&hung, "b.example.com", "x.z.jkbase.app")
                .await
                .is_err()
        );
        assert!(caa_permits(&hung, "b.example.com", false).await.is_err());
    }
}

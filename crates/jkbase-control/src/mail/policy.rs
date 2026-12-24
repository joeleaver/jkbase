//! Outbound policy arithmetic (design §4(d), §4(f)): From alignment, the warm-up cap and the
//! reputation gate. Pure functions over plain numbers, so every threshold is unit-tested apart
//! from the store that feeds them.

use jkbase_common::mail_address::canonical_address;
use jkbase_common::mail_edge::{Stream, address_domain};

/// Default daily send cap once a project is approved (D11a), counted per recipient. Admin-raised
/// through the `mail_sent_per_day` quota, which is also the warm-up ceiling.
pub const DEFAULT_DAILY_CAP: u64 = 200;
/// Messages per minute per project (§4(f), burst 20).
pub const BURST_PER_MINUTE: u32 = 20;
/// The reputation gate counts only once a stream has sent this many (recipients) in the window.
pub const GATE_MIN_SENT: u64 = 100;
/// The `personal` stream is never paused over fewer hard bounces, or fewer complaints, than this:
/// people send little, and small numbers prove nothing (docs/managed-mailboxes-design.md §6.3).
pub const GATE_MIN_PERSONAL_EVENTS: u64 = 5;
/// Rolling window of the gate, in UTC days (7 × 24 h buckets).
pub const GATE_WINDOW_DAYS: u64 = 7;
/// Warm-up doubles the cap once per week of clean sending.
pub const WARMUP_PERIOD_SECS: u64 = 7 * 24 * 3600;

pub fn day_of(unix: u64) -> u64 {
    unix / 86_400
}

/// Whether `domain` is `mail_domain` or a subdomain of it, on a label boundary (so `evilacme.example`
/// is not under `acme.example`). Both are compared lowercased with any trailing dot dropped.
pub fn domain_within(domain: &str, mail_domain: &str) -> bool {
    let d = domain.trim_end_matches('.').to_ascii_lowercase();
    let m = mail_domain.trim_end_matches('.').to_ascii_lowercase();
    !m.is_empty() && (d == m || d.strip_suffix(&m).is_some_and(|rest| rest.ends_with('.')))
}

/// P0-MAIL-2: the mail domain an address may send from — the verified mail domain it falls within
/// — or `None`. Never a name under jkbase's own mail suffix (`m.{domain}`), even if a tenant
/// somehow held a mail domain covering it: jkbase's identities there are associated with tenants'
/// provider tenants (M2b), so the provider is no second barrier for them.
pub fn sending_domain<'a>(
    addr: &str,
    verified: &'a [String],
    mail_suffix: &str,
) -> Option<&'a str> {
    let domain = address_domain(addr)?;
    if domain_within(&domain, mail_suffix) {
        return None;
    }
    verified
        .iter()
        .filter(|m| domain_within(&domain, m))
        // The most specific match wins (a project may verify both `acme.example` and `mail.acme.example`).
        .max_by_key(|m| m.len())
        .map(|m| m.as_str())
}

/// The daily cap today: warm-up doubles [`DEFAULT_DAILY_CAP`] once per clean week since
/// `warmup_start`, up to the admin-set `ceiling`. A ceiling below the default is honoured (an
/// admin may set a project lower).
pub fn effective_daily_cap(ceiling: u64, warmup_start: u64, now: u64) -> u64 {
    if ceiling <= DEFAULT_DAILY_CAP {
        return ceiling;
    }
    let weeks = now.saturating_sub(warmup_start) / WARMUP_PERIOD_SECS;
    // In u128 so a long-approved project saturates at the ceiling instead of wrapping.
    let warmed = (DEFAULT_DAILY_CAP as u128) << weeks.min(64);
    warmed.min(ceiling as u128) as u64
}

/// Rolling counts for one (project, stream), in recipients.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GateCounts {
    pub sent: u64,
    pub hard_bounces: u64,
    pub complaints: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateVerdict {
    Clean,
    /// Hard bounces over 3% of sent.
    Bounces,
    /// Complaints over 0.08% of sent.
    Complaints,
}

/// §4(f): hard bounce > 3% or complaint > 0.08% of what the stream sent in the window, once it
/// has sent at least [`GATE_MIN_SENT`]. Integer arithmetic, so the line is exact: 3 hard bounces
/// in 100 is clean, 4 is not; 8 complaints in 10,000 is clean, 9 is not.
pub fn gate_verdict(c: GateCounts) -> GateVerdict {
    if c.sent < GATE_MIN_SENT {
        return GateVerdict::Clean;
    }
    // u128: no product of two u64 counts overflows, so no saturation can hide a crossing.
    let (sent, hb, cp) = (c.sent as u128, c.hard_bounces as u128, c.complaints as u128);
    if hb * 100 > sent * 3 {
        return GateVerdict::Bounces;
    }
    if cp * 10_000 > sent * 8 {
        return GateVerdict::Complaints;
    }
    GateVerdict::Clean
}

/// [`gate_verdict`] with `stream`'s own floor ([`GATE_MIN_PERSONAL_EVENTS`]), for each cause apart.
pub fn stream_verdict(stream: Stream, mut c: GateCounts) -> GateVerdict {
    if stream == Stream::Personal {
        for n in [&mut c.hard_bounces, &mut c.complaints] {
            if *n < GATE_MIN_PERSONAL_EVENTS {
                *n = 0;
            }
        }
    }
    gate_verdict(c)
}

/// An outbound envelope address in its canonical form ([`canonical_address`]), re-derived on the
/// server rather than trusting the edge's parser; `None` refuses it. ASCII only: the provider
/// takes no SMTPUTF8 local parts (a U-label domain is fine, it canonicalises to A-labels).
pub fn outbound_address(addr: &str) -> Option<String> {
    canonical_address(addr).filter(|a| a.is_ascii())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_within_is_label_bounded() {
        assert!(domain_within("acme.example", "acme.example"));
        assert!(domain_within("mail.ACME.example.", "acme.example"));
        assert!(!domain_within("evilacme.example", "acme.example"));
        assert!(!domain_within("acme.example.evil", "acme.example"));
        assert!(!domain_within("example", "acme.example"));
        assert!(!domain_within("acme.example", ""));
    }

    #[test]
    fn sending_domain_aligns_and_refuses_platform_names() {
        let v = vec!["acme.example".to_string(), "mail.acme.example".to_string()];
        assert_eq!(
            sending_domain("a@acme.example", &v, "m.jkbase.app"),
            Some("acme.example")
        );
        assert_eq!(
            sending_domain("a@x.mail.acme.example", &v, "m.jkbase.app"),
            Some("mail.acme.example")
        );
        assert_eq!(sending_domain("a@other.example", &v, "m.jkbase.app"), None);
        assert_eq!(
            sending_domain("a@evilacme.example", &v, "m.jkbase.app"),
            None
        );
        // Under jkbase's own suffix: refused even if a verified domain would cover it.
        let v2 = vec!["jkbase.app".to_string()];
        assert_eq!(
            sending_domain("confirm@unsub.m.jkbase.app", &v2, "m.jkbase.app"),
            None
        );
        assert_eq!(sending_domain("nope", &v, "m.jkbase.app"), None);
    }

    #[test]
    fn warmup_doubles_weekly_up_to_the_ceiling() {
        let w = WARMUP_PERIOD_SECS;
        assert_eq!(effective_daily_cap(200, 0, 10 * w), 200);
        assert_eq!(effective_daily_cap(50, 0, 10 * w), 50);
        assert_eq!(effective_daily_cap(5000, 0, 0), 200);
        assert_eq!(effective_daily_cap(5000, 0, w), 400);
        assert_eq!(effective_daily_cap(5000, 0, 2 * w + 1), 800);
        assert_eq!(effective_daily_cap(5000, 0, 9 * w), 5000);
        assert_eq!(effective_daily_cap(u64::MAX, 0, 1000 * w), u64::MAX);
        // A warm-up start in the future (a clock step) is week 0, not a panic.
        assert_eq!(effective_daily_cap(5000, 10 * w, 0), 200);
    }

    #[test]
    fn gate_thresholds_are_exact() {
        let g = |sent, hard_bounces, complaints| {
            gate_verdict(GateCounts {
                sent,
                hard_bounces,
                complaints,
            })
        };
        assert_eq!(
            g(99, 99, 99),
            GateVerdict::Clean,
            "below the minimum volume nothing counts"
        );
        assert_eq!(g(100, 3, 0), GateVerdict::Clean);
        assert_eq!(g(100, 4, 0), GateVerdict::Bounces);
        assert_eq!(g(10_000, 0, 8), GateVerdict::Clean);
        assert_eq!(g(10_000, 0, 9), GateVerdict::Complaints);
        assert_eq!(g(100, 0, 1), GateVerdict::Complaints, "1 in 100 is 1%");
        assert_eq!(g(u64::MAX, u64::MAX, 0), GateVerdict::Bounces);
    }

    #[test]
    fn personal_is_never_paused_over_a_handful() {
        let v = |stream, sent, hard_bounces, complaints| {
            let c = GateCounts {
                sent,
                hard_bounces,
                complaints,
            };
            stream_verdict(stream, c)
        };
        let p = Stream::Personal;
        assert_eq!(v(p, 100, 4, 4), GateVerdict::Clean, "4 of each, not 8");
        assert_eq!(v(p, 100, 5, 0), GateVerdict::Bounces);
        assert_eq!(v(p, 100, 0, 5), GateVerdict::Complaints);
        assert_eq!(v(p, 100, 4, 5), GateVerdict::Complaints);
        // The rates and the minimum volume are everyone's.
        assert_eq!(v(p, 1000, 30, 0), GateVerdict::Clean);
        assert_eq!(v(p, 10_000, 0, 8), GateVerdict::Clean);
        assert_eq!(v(p, 99, 99, 99), GateVerdict::Clean);
        for s in [Stream::Transactional, Stream::Marketing] {
            assert_eq!(v(s, 100, 4, 0), GateVerdict::Bounces);
            assert_eq!(v(s, 100, 0, 1), GateVerdict::Complaints);
        }
    }

    #[test]
    fn outbound_address_is_canonical_and_ascii() {
        assert_eq!(
            outbound_address("A@B.example").as_deref(),
            Some("a@b.example")
        );
        assert_eq!(
            outbound_address("\"a\"@b.example").as_deref(),
            Some("a@b.example")
        );
        assert_eq!(
            outbound_address("a@bücher.de").as_deref(),
            Some("a@xn--bcher-kva.de")
        );
        for bad in [
            "",
            "a",
            "@b",
            "a@",
            "a@b@c",
            "a b@c",
            "<a@b>",
            "a@b,c@d",
            "a\r@b",
            "ü@b.example",
            // The server refuses these itself, whatever the edge let through.
            "a@b.example.",
            "\"a b\"@b.example",
            "a@b",
        ] {
            assert_eq!(outbound_address(bad), None, "{bad:?}");
        }
    }
}

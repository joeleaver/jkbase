//! jkbase's own mail DNS records under `m.{domain}` (design §4(c), D6/D7): the [`DnsProvider`]
//! trait, the name guard every write passes through, the desired record set computed from the
//! control store, and the diff that turns "what's published" into creates, updates and deletes.
//!
//! **Blast radius (the reason for the guard).** Cloudflare can't scope a token below a zone, so the
//! token that writes these records could also repoint `api.`, the apex or ACME records. The guard
//! refuses, in code, any write whose name isn't one of the record shapes this module owns:
//!
//! - `jk1|jk2 . dom-<32 hex> . dkim . <suffix>` — a DKIM key (TXT);
//! - `dom-<32 hex> . bounce . <suffix>` — a custom MAIL FROM domain (MX + SPF TXT);
//! - M2b, jkbase's own confirmation identity (§4(l)): `unsub . <suffix>` (the mailto MX),
//!   `jk1|jk2 . _domainkey . unsub . <suffix>` (its DKIM key, TXT) and `bounce . unsub . <suffix>`
//!   (its MAIL FROM, MX + SPF TXT). `unsub` is not a `dom-` id, so no tenant shape can reach it.
//!
//! That is strictly narrower than the design's "under `m.{domain}`" rule: other names under the
//! suffix (anything an operator adds by hand) are neither listed as ours nor touched. Matching is on DNS labels after normalising (lowercase, trailing dot stripped), so
//! `evilm.jkbase.app` or `x.dkim.m.jkbase.app.evil.com` can never pass.

use super::dkim::{Selector, dkim_txt_value, normalize_txt, txt_wire_content};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

/// TTL of every record we write. Short enough that a fix propagates quickly, long enough to keep
/// resolver load trivial (these are looked up once per received message, cached).
pub const MAIL_RECORD_TTL: u32 = 300;

/// The SPF policy published at every bounce domain: SES's senders only, hard fail otherwise.
pub const BOUNCE_SPF: &str = "v=spf1 include:amazonses.com -all";

/// Priority of the bounce domain's MX (one host, so any value works; 10 matches the tenant docs).
pub const BOUNCE_MX_PRIORITY: u16 = 10;

/// Upper bound on writes in one reconcile pass, far under Cloudflare's ~1,200 requests / 5 min.
pub const MAX_WRITES_PER_PASS: usize = 200;

/// Upper bound on deletes in one pass. A store bug that briefly reads as "no mail domains" would
/// otherwise wipe every tenant's DKIM record in one sweep; this turns that into a slow, loud bleed
/// (the error is logged every pass) instead of an instant outage, while legitimate removals still
/// drain in a few passes.
pub const MAX_DELETES_PER_PASS: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordType {
    Txt,
    Mx,
}

impl RecordType {
    pub fn as_str(self) -> &'static str {
        match self {
            RecordType::Txt => "TXT",
            RecordType::Mx => "MX",
        }
    }
}

/// A record to publish. `content` is the provider-wire form: TXT as quoted character-strings
/// ([`txt_wire_content`]), MX as the bare exchange host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsRecord {
    pub name: String,
    pub rtype: RecordType,
    pub content: String,
    pub priority: Option<u16>,
    pub ttl: u32,
}

/// A record as the provider lists it. `rtype` is the provider's type string (so a stray CNAME or
/// A at one of our names is seen, and deleted, rather than silently skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingRecord {
    pub id: String,
    pub name: String,
    pub rtype: String,
    pub content: String,
    pub priority: Option<u16>,
    pub ttl: u32,
}

/// Where jkbase's mail records live. Every implementation must apply [`MailDnsGuard`] itself
/// (`CloudflareDns` checks the name of every create, and fetches and checks the EXISTING record's
/// name before an update or delete), and [`DnsProvider::list_records`] returns only records whose
/// names the guard accepts. The reconciler checks again before calling — two independent fences.
#[async_trait::async_trait]
pub trait DnsProvider: Send + Sync {
    /// Every record whose name the guard accepts.
    async fn list_records(&self) -> Result<Vec<ExistingRecord>>;
    async fn create_record(&self, record: &DnsRecord) -> Result<()>;
    /// Replace record `id` (which must currently be at a guarded name) with `record`.
    async fn update_record(&self, id: &str, record: &DnsRecord) -> Result<()>;
    /// Delete record `id`, which must currently be at a guarded name.
    async fn delete_record(&self, id: &str) -> Result<()>;
    /// Check the provider is usable (credential valid, zone right) before the first pass writes.
    /// Retried by the reconciler until it succeeds; until then nothing is published.
    async fn preflight(&self) -> Result<()> {
        Ok(())
    }
}

/// DNS-name normalisation for comparisons: ASCII-lowercase, one trailing dot stripped.
pub fn normalize_name(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// One of the two record shapes this module owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedName {
    Dkim { selector: Selector, dom_id: String },
    Bounce { dom_id: String },
    /// `unsub.<suffix>`: the mailto unsubscribe address's MX.
    UnsubMx,
    /// `<selector>._domainkey.unsub.<suffix>`: the confirmation identity's DKIM key.
    PlatformDkim { selector: Selector },
    /// `bounce.unsub.<suffix>`: the confirmation identity's MAIL FROM.
    PlatformBounce,
}

/// Whether `s` is a mail-domain id: `dom-` + 32 lowercase hex (128 random bits). Ids are minted
/// server-side and never reused, so a CNAME a former owner's domain still points at can never
/// resolve to a key someone else controls.
pub fn is_dom_id(s: &str) -> bool {
    s.strip_prefix("dom-").is_some_and(|hex| {
        hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The write fence for jkbase's mail records (see the module docs).
#[derive(Debug, Clone)]
pub struct MailDnsGuard {
    suffix: String,
}

impl MailDnsGuard {
    /// `suffix` is the zone jkbase writes under (`m.jkbase.app`). It must be a plain LDH name of at
    /// least three labels, so it can never be a registrable apex or a public suffix.
    pub fn new(suffix: &str) -> Result<Self> {
        let suffix = normalize_name(suffix);
        let labels: Vec<&str> = suffix.split('.').collect();
        let ldh = |l: &str| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        anyhow::ensure!(
            labels.len() >= 3 && labels.iter().all(|l| ldh(l)),
            "mail DNS suffix '{suffix}' must be an LDH name of at least three labels (e.g. m.jkbase.app)"
        );
        Ok(Self { suffix })
    }

    pub fn suffix(&self) -> &str {
        &self.suffix
    }

    /// Classify `name`: `Some` only for exactly one of the two owned shapes under the suffix.
    pub fn classify(&self, name: &str) -> Option<ManagedName> {
        let name = normalize_name(name);
        // Label-boundary match: the name must END in ".<suffix>"; a bare string suffix match
        // would accept "evilm.jkbase.app" for "m.jkbase.app".
        let head = name.strip_suffix(&self.suffix)?.strip_suffix('.')?;
        let labels: Vec<&str> = head.split('.').collect();
        match labels.as_slice() {
            [sel, dom, "dkim"] if is_dom_id(dom) => Some(ManagedName::Dkim {
                selector: Selector::parse(sel)?,
                dom_id: dom.to_string(),
            }),
            [dom, "bounce"] if is_dom_id(dom) => Some(ManagedName::Bounce {
                dom_id: dom.to_string(),
            }),
            ["unsub"] => Some(ManagedName::UnsubMx),
            [sel, "_domainkey", "unsub"] => Some(ManagedName::PlatformDkim {
                selector: Selector::parse(sel)?,
            }),
            ["bounce", "unsub"] => Some(ManagedName::PlatformBounce),
            _ => None,
        }
    }

    /// Refuse any write to a name outside the owned shapes.
    pub fn check(&self, name: &str) -> Result<ManagedName> {
        self.classify(name).ok_or_else(|| {
            anyhow::anyhow!(
                "refusing DNS write to '{name}': not a jkbase mail record under {}",
                self.suffix
            )
        })
    }

    pub fn dkim_name(&self, selector: Selector, dom_id: &str) -> String {
        format!("{selector}.{dom_id}.dkim.{}", self.suffix)
    }

    pub fn bounce_name(&self, dom_id: &str) -> String {
        format!("{dom_id}.bounce.{}", self.suffix)
    }

    /// `unsub.<suffix>`: the confirmation identity, and the mailto unsubscribe domain.
    pub fn unsub_name(&self) -> String {
        format!("unsub.{}", self.suffix)
    }

    /// `<selector>._domainkey.unsub.<suffix>`: the confirmation identity's DKIM key.
    pub fn platform_dkim_name(&self, selector: Selector) -> String {
        format!("{selector}._domainkey.{}", self.unsub_name())
    }
}

/// jkbase's confirmation identity's records (§4(l)): its DKIM key, its MAIL FROM (as a tenant
/// domain's bounce domain), and, once jkbase runs an inbound MX (`mx_host`), the mailto MX.
pub fn platform_records(
    guard: &MailDnsGuard,
    region: &str,
    mx_host: Option<&str>,
    dkim: (Selector, &str),
) -> Vec<DnsRecord> {
    let unsub = guard.unsub_name();
    let bounce = format!("bounce.{unsub}");
    let mut out = vec![
        DnsRecord {
            name: guard.platform_dkim_name(dkim.0),
            rtype: RecordType::Txt,
            content: txt_wire_content(&dkim_txt_value(dkim.1)),
            priority: None,
            ttl: MAIL_RECORD_TTL,
        },
        DnsRecord {
            name: bounce.clone(),
            rtype: RecordType::Mx,
            content: ses_feedback_mx(region),
            priority: Some(BOUNCE_MX_PRIORITY),
            ttl: MAIL_RECORD_TTL,
        },
        DnsRecord {
            name: bounce,
            rtype: RecordType::Txt,
            content: txt_wire_content(BOUNCE_SPF),
            priority: None,
            ttl: MAIL_RECORD_TTL,
        },
    ];
    if let Some(mx) = mx_host {
        out.push(DnsRecord {
            name: unsub,
            rtype: RecordType::Mx,
            content: normalize_name(mx),
            priority: Some(BOUNCE_MX_PRIORITY),
            ttl: MAIL_RECORD_TTL,
        });
    }
    out
}

/// The SES custom-MAIL-FROM feedback MX for `region` (the bounce domain's MX).
pub fn ses_feedback_mx(region: &str) -> String {
    format!("feedback-smtp.{region}.amazonses.com")
}

/// What one verified mail domain contributes to the desired set: the bounce domain, plus one DKIM
/// key per selector that currently has a published key (active, pending, or retiring inside its
/// grace week).
pub struct DomainDnsInput<'a> {
    pub dom_id: &'a str,
    pub dkim: Vec<(Selector, &'a str)>,
}

/// Build the desired records for `domains`.
pub fn desired_records(guard: &MailDnsGuard, region: &str, domains: &[DomainDnsInput<'_>]) -> Vec<DnsRecord> {
    let mut out = Vec::new();
    for d in domains {
        let bounce = guard.bounce_name(d.dom_id);
        out.push(DnsRecord {
            name: bounce.clone(),
            rtype: RecordType::Mx,
            content: ses_feedback_mx(region),
            priority: Some(BOUNCE_MX_PRIORITY),
            ttl: MAIL_RECORD_TTL,
        });
        out.push(DnsRecord {
            name: bounce,
            rtype: RecordType::Txt,
            content: txt_wire_content(BOUNCE_SPF),
            priority: None,
            ttl: MAIL_RECORD_TTL,
        });
        for (selector, public) in &d.dkim {
            out.push(DnsRecord {
                name: guard.dkim_name(*selector, d.dom_id),
                rtype: RecordType::Txt,
                content: txt_wire_content(&dkim_txt_value(public)),
                priority: None,
                ttl: MAIL_RECORD_TTL,
            });
        }
    }
    out
}

/// One provider operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsOp {
    Create(DnsRecord),
    Update { id: String, record: DnsRecord },
    Delete { id: String, name: String },
}

/// Whether a published record already says what `want` says (TXT compared by logical value, so a
/// provider re-chunking the strings isn't churn).
fn matches(existing: &ExistingRecord, want: &DnsRecord) -> bool {
    if existing.ttl != want.ttl {
        return false;
    }
    match want.rtype {
        RecordType::Txt => normalize_txt(&existing.content) == normalize_txt(&want.content),
        RecordType::Mx => {
            normalize_name(&existing.content) == normalize_name(&want.content)
                && existing.priority == want.priority
        }
    }
}

/// Turn `existing` into `desired`. Records at names the guard rejects are ignored entirely (never
/// deleted, never updated) — that is the second fence after the provider's own listing filter.
/// Per (name, type) we keep one record: a matching one if any, else the first is updated; extras
/// are deleted. Any (name, type) at an owned name that isn't desired is deleted, including types we
/// never write (a stray CNAME at one of our names would shadow everything else there).
pub fn diff(guard: &MailDnsGuard, existing: &[ExistingRecord], desired: &[DnsRecord]) -> Vec<DnsOp> {
    let mut want: BTreeMap<(String, String), &DnsRecord> = BTreeMap::new();
    for d in desired {
        want.insert((normalize_name(&d.name), d.rtype.as_str().to_string()), d);
    }
    let mut have: BTreeMap<(String, String), Vec<&ExistingRecord>> = BTreeMap::new();
    for e in existing {
        if guard.classify(&e.name).is_none() {
            continue;
        }
        have.entry((normalize_name(&e.name), e.rtype.to_ascii_uppercase()))
            .or_default()
            .push(e);
    }
    let mut ops = Vec::new();
    let keys: BTreeSet<&(String, String)> = want.keys().chain(have.keys()).collect();
    for key in keys {
        let records = have.get(key).map(Vec::as_slice).unwrap_or(&[]);
        match want.get(key) {
            None => ops.extend(records.iter().map(|e| DnsOp::Delete {
                id: e.id.clone(),
                name: e.name.clone(),
            })),
            Some(w) => {
                let keep = records.iter().position(|e| matches(e, w));
                match (keep, records.first()) {
                    (Some(_), _) => {}
                    (None, Some(first)) => ops.push(DnsOp::Update {
                        id: first.id.clone(),
                        record: (*w).clone(),
                    }),
                    (None, None) => ops.push(DnsOp::Create((*w).clone())),
                }
                let kept = keep.unwrap_or(0);
                for (i, e) in records.iter().enumerate() {
                    if i != kept {
                        ops.push(DnsOp::Delete {
                            id: e.id.clone(),
                            name: e.name.clone(),
                        });
                    }
                }
            }
        }
    }
    ops
}

/// Apply the pass budget: creates and updates first (they restore service), then at most
/// `max_deletes` deletes (the reconciler's remaining allowance: [`MAX_DELETES_PER_PASS`] per sweep
/// interval of wall-clock time, however often kicks run passes), all within [`MAX_WRITES_PER_PASS`]. Returns the ops to run and
/// how many were deferred to a later pass.
pub fn budget(ops: Vec<DnsOp>, max_deletes: usize) -> (Vec<DnsOp>, usize) {
    let total = ops.len();
    let (deletes, writes): (Vec<DnsOp>, Vec<DnsOp>) =
        ops.into_iter().partition(|o| matches!(o, DnsOp::Delete { .. }));
    let mut out: Vec<DnsOp> = writes.into_iter().take(MAX_WRITES_PER_PASS).collect();
    let room = MAX_WRITES_PER_PASS.saturating_sub(out.len()).min(max_deletes);
    out.extend(deletes.into_iter().take(room));
    let deferred = total - out.len();
    (out, deferred)
}

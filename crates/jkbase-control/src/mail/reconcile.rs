//! The mail DNS reconciler (design §4(c), D7): the control store is the source of truth, and on
//! every mint, rotation or removal (a kick) and on a periodic sweep, the [`DnsProvider`] is made to
//! match it — create, update, delete, idempotently. A record deleted by hand comes back; a removed
//! domain's records go away. The same pass drives the DKIM rotation clock: it garbage-collects
//! unbound mail domains, retires keys whose grace week is over, and promotes a pending key once it
//! has been visible at a public resolver for a negative-cache TTL. It also creates and publishes
//! jkbase's own confirmation identity (`unsub.{suffix}`, M2b).

use super::dkim::{Selector, dkim_txt_value, generate_dkim_key, normalize_txt};
use super::dns::{
    DnsOp, DnsProvider, DomainDnsInput, MAX_DELETES_PER_PASS, MailDnsGuard, budget, desired_records, diff,
    normalize_name, platform_records,
};
use crate::api::DnsLookup;
use crate::store::{PlatformMailIdentity, Store, platform_confirm_domain};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Periodic sweep interval (kicks run a pass sooner).
pub const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);
/// After a kick, wait this long so a burst of API calls costs one pass.
const KICK_DEBOUNCE: Duration = Duration::from_secs(2);
/// A kicked pass starts no sooner than this after the previous pass started. Kicks come from
/// tenant API calls (verify, rotate, remove, approval) and each pass lists the whole zone at the
/// DNS provider, so this is what bounds the provider calls every tenant together can cause: one
/// pass per interval, however many kick. A per-tenant limiter would add nothing — kicks coalesce
/// into one pass for everyone, so the platform-wide rate is the one that matters.
pub const KICK_MIN_INTERVAL: Duration = Duration::from_secs(30);

/// When a pass kicked at `kicked` may start, the previous one having started at `last_start`.
pub(crate) fn kicked_pass_at(
    last_start: tokio::time::Instant,
    kicked: tokio::time::Instant,
) -> tokio::time::Instant {
    (kicked + KICK_DEBOUNCE).max(last_start + KICK_MIN_INTERVAL)
}

/// Wait for the next pass of a loop whose last pass started at `last_start`: `wait` from now, or
/// sooner on a kick, paced by [`kicked_pass_at`]. Kicks during the wait coalesce into one permit.
pub(crate) async fn until_next_pass(
    kick: &tokio::sync::Notify,
    last_start: tokio::time::Instant,
    wait: Duration,
) {
    tokio::select! {
        _ = kick.notified() => {
            tokio::time::sleep_until(kicked_pass_at(last_start, tokio::time::Instant::now())).await
        }
        _ = tokio::time::sleep(wait) => {}
    }
}
/// Provider preflight retry backoff (doubling between these bounds).
const PREFLIGHT_BACKOFF_MIN: Duration = Duration::from_secs(30);
const PREFLIGHT_BACKOFF_MAX: Duration = Duration::from_secs(600);

/// What jkbase's mail DNS looks like on this server, shared by the API (to print the records a
/// tenant must publish) and the reconciler.
#[derive(Clone)]
pub struct MailSettings {
    pub guard: MailDnsGuard,
    /// SES region (D12): the bounce domains' feedback MX.
    pub ses_region: String,
    /// Wakes the reconciler after a store change.
    pub kick: Arc<tokio::sync::Notify>,
    /// Wakes the provider provisioner (M2) after an approval, pause, domain or project change.
    pub provision_kick: Arc<tokio::sync::Notify>,
    /// Bounds concurrent RSA keygens platform-wide (each is ~100 ms of a core even optimised), so
    /// many tenants verifying or rotating at once can't monopolise the control plane's CPU.
    pub keygen_permits: Arc<tokio::sync::Semaphore>,
    /// jkbase's inbound MX host (`mx.{domain}`), the mailto unsubscribe address's MX target. `None`
    /// publishes no `unsub.` MX (the HTTPS one-click still works).
    pub mx_host: Option<String>,
    /// The reconciler's delete budget. Held here, not in the loop, so a supervisor restart after a
    /// panic resumes the window instead of opening a fresh one (restarts would multiply the cap).
    pub(crate) deletes: Arc<std::sync::Mutex<DeleteWindow>>,
}

impl MailSettings {
    pub fn new(suffix: &str, ses_region: &str) -> Result<Self> {
        let region_ok = !ses_region.is_empty()
            && ses_region.len() <= 32
            && ses_region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        anyhow::ensure!(region_ok, "invalid SES region '{ses_region}'");
        Ok(Self {
            guard: MailDnsGuard::new(suffix)?,
            ses_region: ses_region.to_string(),
            kick: Arc::new(tokio::sync::Notify::new()),
            provision_kick: Arc::new(tokio::sync::Notify::new()),
            keygen_permits: Arc::new(tokio::sync::Semaphore::new(2)),
            mx_host: None,
            deletes: Arc::new(std::sync::Mutex::new(DeleteWindow::new(
                tokio::time::Instant::now(),
            ))),
        })
    }

    fn delete_window(&self) -> std::sync::MutexGuard<'_, DeleteWindow> {
        // Only ever held for arithmetic, never across a call: a poisoned lock's state is sound.
        self.deletes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn spend_delete(&self) {
        self.delete_window().record(1);
    }

    pub fn with_mx_host(mut self, mx_host: &str) -> Self {
        self.mx_host = Some(normalize_name(mx_host));
        self
    }

    /// A mail domain, key state, approval or pause changed: wake both the DNS reconciler and the
    /// provider provisioner (each debounces).
    pub fn changed(&self) {
        self.kick.notify_one();
        self.provision_kick.notify_one();
    }
}

/// Counts from one pass (logged; asserted on in tests).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub gc_domains: usize,
    pub retired_keys: usize,
    pub created: usize,
    pub updated: usize,
    pub deleted: usize,
    pub deferred: usize,
    pub failed: usize,
    pub marked_visible: usize,
    pub promoted: usize,
    /// Promotion-ready keys held until the delivery provider signs with them.
    pub awaiting_provider: usize,
    /// Mail rows skipped unread (deletes are held while any are).
    pub unreadable: usize,
}

/// Whether `name` currently answers a TXT whose logical value is exactly `want` at the resolver
/// behind `lookup`. `Err` = the lookup failed (not evidence either way).
async fn txt_visible(lookup: &DnsLookup, name: &str, want: &str) -> Result<bool> {
    let answers = lookup(name.to_string(), "TXT").await?;
    Ok(answers.iter().any(|a| normalize_txt(a) == want))
}

/// One reconcile pass. Store errors abort the pass (never read as "no domains"); a row that can't be
/// decoded is skipped (and holds the pass's deletes); individual provider operations that fail are
/// logged, counted and retried next pass.
pub async fn run_pass(
    store: &Store,
    provider: Option<&dyn DnsProvider>,
    lookup: &DnsLookup,
    settings: &MailSettings,
    now: u64,
    max_deletes: usize,
) -> Result<PassReport> {
    let mut report = PassReport::default();
    let store_c = store.clone();
    report.gc_domains = tokio::task::spawn_blocking(move || store_c.gc_mail_domains(now))
        .await??
        .len();
    let store_c = store.clone();
    report.retired_keys =
        tokio::task::spawn_blocking(move || store_c.retire_expired_dkim(now)).await??;

    // jkbase's confirmation identity exists whether or not records are published here (dev, the
    // on-box e2e, a host whose mail DNS is managed elsewhere): the provisioner registers it and
    // confirmations lease only once it has.
    let platform = ensure_platform_identity(store, settings, now).await?;
    let Some(provider) = provider else {
        return Ok(report);
    };
    let guard = &settings.guard;
    let store_c = store.clone();
    let set =
        tokio::task::spawn_blocking(move || store_c.list_publishable_mail_domains()).await??;
    let publishable = set.domains;
    // A row we couldn't read may own records that look unwanted: create and update, delete nothing.
    report.unreadable = set.unreadable;
    let max_deletes = if set.unreadable > 0 {
        tracing::error!(unreadable = set.unreadable,
            "mail DNS: unreadable mail rows; holding every delete this pass");
        0
    } else {
        max_deletes
    };
    let inputs: Vec<DomainDnsInput<'_>> = publishable
        .iter()
        .filter_map(|p| {
            p.dkim.as_ref().map(|d| DomainDnsInput {
                dom_id: &p.domain.dom_id,
                dkim: d.published(),
            })
        })
        .collect();
    let mut desired = desired_records(guard, &settings.ses_region, &inputs);
    desired.extend(platform_records(
        guard,
        &settings.ses_region,
        settings.mx_host.as_deref(),
        (platform.key.selector, &platform.key.public_spki_b64),
    ));

    let existing = provider.list_records().await?;
    let existing_names: HashMap<&str, &str> =
        existing.iter().map(|e| (e.id.as_str(), e.name.as_str())).collect();
    let (ops, deferred) = budget(diff(guard, &existing, &desired), max_deletes);
    report.deferred = deferred;
    if deferred > 0 {
        tracing::warn!(deferred, "mail DNS: pass budget reached; the rest waits for the next pass");
    }
    for op in ops {
        // Second fence: re-check every name (and an update's EXISTING name) before calling out.
        let result = match &op {
            DnsOp::Create(r) => match guard.check(&r.name) {
                Ok(_) => provider.create_record(r).await,
                Err(e) => Err(e),
            },
            DnsOp::Update { id, record } => {
                let old = existing_names.get(id.as_str()).copied().unwrap_or("");
                match guard.check(old).and_then(|_| guard.check(&record.name)) {
                    Ok(_) => provider.update_record(id, record).await,
                    Err(e) => Err(e),
                }
            }
            DnsOp::Delete { id, name } => match guard.check(name) {
                Ok(_) => {
                    // Charged before the call: one made just before a panic still counts.
                    settings.spend_delete();
                    provider.delete_record(id).await
                }
                Err(e) => Err(e),
            },
        };
        match (result, &op) {
            (Ok(()), DnsOp::Create(_)) => report.created += 1,
            (Ok(()), DnsOp::Update { .. }) => report.updated += 1,
            (Ok(()), DnsOp::Delete { .. }) => report.deleted += 1,
            (Err(e), op) => {
                report.failed += 1;
                tracing::error!(error = %e, ?op, "mail DNS operation failed");
            }
        }
    }

    // Rotation clock: a pending key is credited as visible only when the public resolver returns
    // exactly its record, and promoted only a negative-cache TTL after that first sighting.
    for p in &publishable {
        let Some(pending) = p.dkim.as_ref().and_then(|d| d.pending.as_ref()) else {
            continue;
        };
        let public = pending.key.public_spki_b64.clone();
        let dom_id = p.domain.dom_id.clone();
        if pending.visible_since.is_none() {
            let name = guard.dkim_name(pending.key.selector, &dom_id);
            match txt_visible(lookup, &name, &dkim_txt_value(&public)).await {
                Ok(true) => {
                    let (s, d, k) = (store.clone(), dom_id.clone(), public.clone());
                    if tokio::task::spawn_blocking(move || s.mark_dkim_pending_visible(&d, &k, now))
                        .await??
                    {
                        report.marked_visible += 1;
                    }
                }
                Ok(false) => {}
                Err(e) => tracing::warn!(error = %e, %name, "mail DNS: visibility lookup failed"),
            }
            continue;
        }
        // The provider must already sign with the pending key (the provisioner switches it once
        // promotion-ready), or mail would be signed by the outgoing key after the promotion
        // dropped it from `active` — fine for a week, but the provider would never move.
        let (s, d) = (store.clone(), dom_id.clone());
        let signing = tokio::task::spawn_blocking(move || s.provider_signing_key(&d)).await??;
        if signing.is_some_and(|k| k != public) {
            report.awaiting_provider += 1;
            continue;
        }
        let s = store.clone();
        if tokio::task::spawn_blocking(move || s.promote_dkim_pending(&dom_id, &public, now)).await??
        {
            report.promoted += 1;
        }
    }
    Ok(report)
}

/// jkbase's confirmation identity (`store::mail_platform`), its DKIM key generated on first use.
async fn ensure_platform_identity(
    store: &Store,
    settings: &MailSettings,
    now: u64,
) -> Result<PlatformMailIdentity> {
    let domain = platform_confirm_domain(settings.guard.suffix());
    let s = store.clone();
    if let Some(p) = tokio::task::spawn_blocking(move || s.get_platform_mail_identity())
        .await??
        .filter(|p| p.domain == domain)
    {
        return Ok(p);
    }
    let _permit = settings.keygen_permits.acquire().await?;
    let s = store.clone();
    tokio::task::spawn_blocking(move || {
        let key = generate_dkim_key(Selector::Jk1, now)?;
        s.put_platform_mail_identity_if_absent(PlatformMailIdentity {
            domain,
            key,
            provider_ready: false,
            notices_ready: false,
        })
    })
    .await?
}

/// The reconciler's delete allowance: [`MAX_DELETES_PER_PASS`] per [`SWEEP_EVERY`] of wall-clock
/// time, shared by every pass in the window (and every restart of the loop: [`MailSettings`] holds
/// it). A delete is charged as it is attempted, so a failed or interrupted one still counts.
pub(crate) struct DeleteWindow {
    start: tokio::time::Instant,
    used: usize,
}

impl DeleteWindow {
    pub(crate) fn new(now: tokio::time::Instant) -> Self {
        Self { start: now, used: 0 }
    }

    /// Deletes the next pass may make (starting a new window if the current one is over).
    pub(crate) fn allowance(&mut self, now: tokio::time::Instant) -> usize {
        if now.saturating_duration_since(self.start) >= SWEEP_EVERY {
            self.start = now;
            self.used = 0;
        }
        MAX_DELETES_PER_PASS.saturating_sub(self.used)
    }

    pub(crate) fn record(&mut self, deleted: usize) {
        self.used = self.used.saturating_add(deleted);
    }
}

/// Run passes forever: immediately, then on each kick (debounced) or every [`SWEEP_EVERY`]. Without
/// a provider (no DNS credential configured) passes still garbage-collect and retire, but publish
/// nothing — and since a pending key can't become visible, no rotation completes.
pub async fn reconcile_loop(
    store: Store,
    provider: Option<Arc<dyn DnsProvider>>,
    lookup: DnsLookup,
    settings: MailSettings,
) {
    // The provider is used only once its preflight passed: a provider outage or a bad credential
    // at boot must never stop the server, so it is retried here (with backoff) instead.
    let mut ready = false;
    let mut next_preflight = tokio::time::Instant::now();
    let mut preflight_backoff = PREFLIGHT_BACKOFF_MIN;
    // Deletes are budgeted per SWEEP_EVERY of wall-clock time, not per pass (and not per run of
    // this loop: the window lives in `settings`), so tenant-triggered kicks or panic restarts can't
    // turn a store bug that reads as "no domains" into a fast drain of the zone.
    loop {
        if let Some(p) = provider.as_deref()
            && !ready
            && tokio::time::Instant::now() >= next_preflight
        {
            match p.preflight().await {
                Ok(()) => {
                    ready = true;
                    tracing::info!("mail DNS provider ready");
                }
                Err(e) => {
                    tracing::error!(error = %e, retry_in = ?preflight_backoff,
                        "mail DNS provider preflight failed; publishing nothing until it passes");
                    next_preflight = tokio::time::Instant::now() + preflight_backoff;
                    preflight_backoff = (preflight_backoff * 2).min(PREFLIGHT_BACKOFF_MAX);
                }
            }
        }
        let started = tokio::time::Instant::now();
        let allowance = settings.delete_window().allowance(started);
        let active = if ready { provider.as_deref() } else { None };
        let now = crate::auth::timestamp();
        match run_pass(&store, active, &lookup, &settings, now, allowance).await {
            Ok(r) => {
                if r != PassReport::default() {
                    tracing::info!(report = ?r, "mail DNS reconcile pass");
                }
            }
            Err(e) => tracing::error!(error = %e, "mail DNS reconcile pass failed"),
        }
        let wait = if provider.is_some() && !ready {
            SWEEP_EVERY.min(next_preflight.saturating_duration_since(tokio::time::Instant::now()))
        } else {
            SWEEP_EVERY
        };
        until_next_pass(&settings.kick, started, wait).await;
    }
}

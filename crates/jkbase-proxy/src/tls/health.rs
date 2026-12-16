//! Tenant-cert issuance health: per-host dedupe / backoff / give-up / budget blocks
//! (persisted), and the global token bucket for tenant-initiated orders.

use super::{CertManager, unix_now};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::warn;

/// Tenant certs (custom + wildcard) back off exponentially from here (doubling per
/// consecutive failure)…
pub(super) const ISSUE_BACKOFF_BASE: u64 = 5 * 60;
/// …up to this cap…
const ISSUE_BACKOFF_MAX: u64 = 24 * 60 * 60;
/// …and a WILDCARD gives up after this many consecutive failures (~10.5h of retries)
/// until the owner re-verifies. (A custom domain keeps retrying at the cap: its DNS is
/// often pointed late.)
pub(super) const WILDCARD_MAX_FAILURES: u32 = 8;
/// Where issue health (backoff / give-up / budget blocks) persists across restarts.
pub(super) const ISSUE_HEALTH_FILE: &str = "issue-health.json";

/// Per-host issuance health: in-flight dedupe, exponential backoff, give-up, budget
/// block. Unix seconds, so it persists ([`ISSUE_HEALTH_FILE`]) — a restart must not
/// re-arm a host that gave up or refund a backoff.
#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize)]
struct IssueHealth {
    /// Consecutive failures of any kind; drives the backoff.
    failures: u32,
    /// Consecutive failures that may count toward give-up (tenant-caused, on a host with
    /// no cert yet); [`WILDCARD_MAX_FAILURES`] of them stops issuance until re-verify.
    #[serde(default)]
    strikes: u32,
    next_attempt: Option<u64>,
    gave_up: bool,
    blocked_until: Option<u64>,
    #[serde(skip)]
    in_flight: bool,
}

#[derive(Default, Debug, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(super) struct IssueHealthBook(HashMap<String, IssueHealth>);

fn issue_backoff(failures: u32) -> u64 {
    let exp = failures.saturating_sub(1).min(20);
    ISSUE_BACKOFF_BASE
        .saturating_mul(1u64 << exp)
        .min(ISSUE_BACKOFF_MAX)
}

impl IssueHealthBook {
    pub(super) fn due(&self, host: &str, now: u64) -> bool {
        self.0
            .get(host)
            .is_none_or(|h| !h.in_flight && !h.gave_up && h.next_attempt.is_none_or(|t| now >= t))
    }
    /// Take the host's order slot; `false` if not due (in flight, backing off, blocked,
    /// gave up).
    pub(super) fn begin(&mut self, host: &str, now: u64) -> bool {
        if !self.due(host, now) {
            return false;
        }
        let h = self.0.entry(host.to_string()).or_default();
        h.in_flight = true;
        h.blocked_until = None;
        true
    }
    /// Give the slot back without an attempt (a transient platform-side throttle).
    pub(super) fn release(&mut self, host: &str) {
        if let Some(h) = self.0.get_mut(host) {
            h.in_flight = false;
        }
    }
    pub(super) fn succeed(&mut self, host: &str) {
        self.0.remove(host);
    }
    /// Record a failed attempt; returns `true` once the host has given up. Every failure
    /// backs off; only a `strike` counts toward give-up.
    pub(super) fn fail(&mut self, host: &str, now: u64, strike: bool) -> bool {
        let h = self.0.entry(host.to_string()).or_default();
        h.in_flight = false;
        h.failures = h.failures.saturating_add(1);
        if strike {
            h.strikes = h.strikes.saturating_add(1);
        }
        if h.strikes >= WILDCARD_MAX_FAILURES {
            h.gave_up = true;
        } else {
            h.next_attempt = Some(now + issue_backoff(h.failures));
        }
        h.gave_up
    }
    /// The owner's order budget is spent: park the host until `until` (not a failure).
    pub(super) fn block(&mut self, host: &str, until: u64) {
        let h = self.0.entry(host.to_string()).or_default();
        h.in_flight = false;
        h.blocked_until = Some(until);
        h.next_attempt = Some(until);
    }
    /// `Some(retry_at)` when issuance is stopped (see [`HostCertState::Failed`]).
    ///
    /// [`HostCertState::Failed`]: super::HostCertState::Failed
    pub(super) fn stopped(&self, host: &str, now: u64) -> Option<Option<u64>> {
        let h = self.0.get(host)?;
        if h.gave_up {
            Some(None)
        } else {
            h.blocked_until.filter(|&t| t > now).map(Some)
        }
    }
    /// Owner re-verified (or the name was released): forget the history, but keep an
    /// in-flight marker so a concurrent order isn't duplicated. The ORDER budget is not
    /// here — it lives in the control store, keyed by tenant, and is never reset.
    pub(super) fn reset(&mut self, host: &str) {
        match self.0.get_mut(host) {
            Some(h) if h.in_flight => {
                *h = IssueHealth {
                    in_flight: true,
                    ..Default::default()
                }
            }
            _ => {
                self.0.remove(host);
            }
        }
    }
}

/// Global bucket for TENANT-initiated orders (custom + wildcard), across all tenants:
/// `capacity` orders, refilled evenly over 3 h. Platform certs (apex, `*.db`) never draw
/// from it, so whatever the account's limit is beyond `capacity` stays reserved for them.
/// The bottom `reserve` tokens only serve RENEWALS of certs already issued, so new-cert
/// churn (whoever's) can never block a renewal; one tenant's share of the rest is capped
/// by its persisted budget (`AcmeOrderBudget::share_max`). In memory: a restart refills
/// it, but restarts aren't tenant-triggerable, and the per-tenant budget still binds.
#[derive(Debug)]
pub(super) struct TokenBucket {
    capacity: f64,
    reserve: f64,
    tokens: f64,
    per_sec: f64,
    last: u64,
}

impl TokenBucket {
    pub(super) fn per_3h(capacity: u32, renewal_reserve_percent: u32, now: u64) -> Self {
        let capacity = f64::from(capacity);
        Self {
            capacity,
            reserve: capacity * f64::from(renewal_reserve_percent.min(100)) / 100.0,
            tokens: capacity,
            per_sec: capacity / (3.0 * 3600.0),
            last: now,
        }
    }
    pub(super) fn try_take(&mut self, now: u64, renewal: bool) -> bool {
        let dt = now.saturating_sub(self.last) as f64;
        self.last = now.max(self.last);
        self.tokens = (self.tokens + dt * self.per_sec).min(self.capacity);
        let need = if renewal { 1.0 } else { 1.0 + self.reserve };
        if self.tokens >= need {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
    pub(super) fn refund(&mut self) {
        self.tokens = (self.tokens + 1.0).min(self.capacity);
    }
}

/// The persisted issue-health book (empty if absent/unreadable — fail open to "retry",
/// which the order budgets still bound).
pub(super) fn load_health(path: &Path) -> IssueHealthBook {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Run a PLATFORM cert order (`mx.`, `*.db`) under the same per-host backoff tenant certs use,
/// keyed `platform:<name>` so no tenant host can share (or reset) its entry. Let's Encrypt allows
/// 5 failed validations per hostname per hour; a retry every reconcile tick (5 min) would pass that
/// and lock the name out, while the doubling backoff makes at most 4 attempts in the first hour.
/// Platform orders never give up (no strikes) and never draw on the tenant budgets. `None` = not
/// due (backing off, or an order already in flight).
pub(super) async fn platform_order(
    book: &Mutex<IssueHealthBook>,
    dirty: &AtomicBool,
    key: &str,
    now: impl Fn() -> u64,
    order: impl Future<Output = anyhow::Result<()>>,
) -> Option<anyhow::Result<()>> {
    let key = format!("platform:{key}");
    if !book.lock().unwrap().begin(&key, now()) {
        return None;
    }
    dirty.store(true, Ordering::Release);
    let outcome = order.await;
    {
        let mut b = book.lock().unwrap();
        match &outcome {
            Ok(()) => b.succeed(&key),
            Err(_) => {
                b.fail(&key, now(), false);
            }
        }
    }
    dirty.store(true, Ordering::Release);
    Some(outcome)
}

impl CertManager {
    /// [`platform_order`] on this manager's book.
    pub(super) async fn platform_order(
        &self,
        name: &str,
        order: impl Future<Output = anyhow::Result<()>>,
    ) -> Option<anyhow::Result<()>> {
        platform_order(&self.health, &self.health_dirty, name, unix_now, order).await
    }

    /// Mutate the issue-health book in memory; [`Self::flush_health`] persists it (once
    /// per reconcile tick / explicit request, off the lock, async I/O).
    pub(super) fn with_health<R>(&self, f: impl FnOnce(&mut IssueHealthBook) -> R) -> R {
        let out = f(&mut self.health.lock().unwrap());
        self.health_dirty.store(true, Ordering::Release);
        out
    }

    /// Persist the issue-health book if it changed (best-effort, atomic replace). A crash
    /// loses at most the last tick's changes, which the order budgets still bound.
    pub(super) async fn flush_health(&self) {
        let _flushing = self.health_flush.lock().await;
        if !self.health_dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let Ok(json) = serde_json::to_vec(&*self.health.lock().unwrap()) else {
            return;
        };
        let path = self.cfg.cert_dir.join(ISSUE_HEALTH_FILE);
        let tmp = path.with_extension("json.tmp");
        let written = match tokio::fs::write(&tmp, json).await {
            Ok(()) => tokio::fs::rename(&tmp, &path).await,
            Err(e) => Err(e),
        };
        if let Err(e) = written {
            self.health_dirty.store(true, Ordering::Release);
            warn!(error = %e, "failed to persist certificate issue health");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_backoff_doubles_to_a_day_then_wildcards_give_up_until_reset() {
        assert_eq!(issue_backoff(1), 5 * 60);
        assert_eq!(issue_backoff(2), 10 * 60);
        assert_eq!(issue_backoff(4), 40 * 60);
        assert_eq!(issue_backoff(9), 1280 * 60);
        assert_eq!(issue_backoff(10), ISSUE_BACKOFF_MAX);
        assert_eq!(issue_backoff(u32::MAX), ISSUE_BACKOFF_MAX);

        let mut book = IssueHealthBook::default();
        let h = "*.play.develup.win";
        let t0 = 1_000_000u64;
        assert!(book.begin(h, t0));
        // In flight: no duplicate order.
        assert!(!book.due(h, t0));
        assert!(!book.fail(h, t0, true));
        assert!(!book.due(h, t0 + 4 * 60));
        assert!(book.due(h, t0 + 5 * 60));
        let mut now = t0;
        for n in 2..=WILDCARD_MAX_FAILURES {
            now += ISSUE_BACKOFF_MAX;
            assert!(book.begin(h, now), "attempt {n}");
            assert_eq!(book.fail(h, now, true), n == WILDCARD_MAX_FAILURES);
        }
        // Given up: never due again, however long we wait…
        assert_eq!(book.stopped(h, now), Some(None));
        assert!(!book.due(h, now + ISSUE_BACKOFF_MAX * 30));
        // …until the owner re-verifies.
        book.reset(h);
        assert!(book.due(h, now));
        assert!(book.begin(h, now));
        book.succeed(h);
        assert!(book.stopped(h, now).is_none() && book.due(h, now));
        // A reset during an in-flight order keeps it deduped.
        assert!(book.begin(h, now));
        book.reset(h);
        assert!(!book.due(h, now));

        // A custom host never gives up: it keeps retrying at the cap.
        let c = "docs.example.com";
        let mut now = t0;
        for _ in 0..50 {
            assert!(book.begin(c, now));
            assert!(!book.fail(c, now, false));
            now += ISSUE_BACKOFF_MAX;
        }
        assert!(book.due(c, now));
    }

    #[test]
    fn a_budget_block_reports_failed_with_a_retry_time_and_then_expires() {
        let mut book = IssueHealthBook::default();
        let h = "*.play.develup.win";
        assert!(book.begin(h, 100));
        book.block(h, 500);
        assert_eq!(book.stopped(h, 100), Some(Some(500)));
        assert!(!book.due(h, 499));
        assert!(book.due(h, 500));
        assert!(book.stopped(h, 500).is_none());
        // A block isn't a failure: no backoff growth.
        assert!(book.begin(h, 500));
        assert!(!book.fail(h, 500, true));
        assert_eq!(book.0[h].failures, 1);
    }

    /// Review: give-up state must survive a restart.
    #[test]
    fn issue_health_persists_give_up_and_backoff_but_not_in_flight() {
        let mut book = IssueHealthBook::default();
        for i in 0..WILDCARD_MAX_FAILURES {
            assert!(book.begin("*.a.example.com", u64::from(i) * ISSUE_BACKOFF_MAX));
            book.fail("*.a.example.com", u64::from(i) * ISSUE_BACKOFF_MAX, true);
        }
        assert!(book.begin("docs.example.com", 0));
        book.fail("docs.example.com", 0, false);
        assert!(book.begin("*.inflight.example.com", 0));

        let dir = std::env::temp_dir().join(format!("jk-health-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(ISSUE_HEALTH_FILE);
        std::fs::write(&path, serde_json::to_vec(&book).unwrap()).unwrap();
        let back = load_health(&path);
        assert_eq!(back.stopped("*.a.example.com", u64::MAX), Some(None));
        assert!(!back.due("docs.example.com", 1));
        assert!(back.due("docs.example.com", ISSUE_BACKOFF_BASE));
        // An order in flight at shutdown didn't finish: it's due again after restart.
        assert!(back.due("*.inflight.example.com", 0));
        // A missing / corrupt file is an empty book.
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_health(&path).0.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tenant_bucket_caps_orders_per_3h_and_refills() {
        let mut b = TokenBucket::per_3h(60, 0, 0);
        for _ in 0..60 {
            assert!(b.try_take(0, false));
        }
        assert!(!b.try_take(0, false));
        // One order's worth refills every 3 minutes.
        assert!(!b.try_take(179, false));
        assert!(b.try_take(180, false));
        assert!(!b.try_take(180, false));
        b.refund();
        assert!(b.try_take(180, false));
        // Never above capacity, however long idle.
        let mut b = TokenBucket::per_3h(2, 0, 0);
        assert!(
            b.try_take(1_000_000, false)
                && b.try_take(1_000_000, false)
                && !b.try_take(1_000_000, false)
        );
        // Zero disables tenant issuance entirely.
        assert!(!TokenBucket::per_3h(0, 0, 0).try_take(1_000_000, true));
    }

    /// Review N2: new-cert churn can drain only the unreserved part of the bucket;
    /// renewals of already-issued certs can always use the reserve.
    #[test]
    fn renewal_reserve_survives_new_cert_churn() {
        let mut b = TokenBucket::per_3h(60, 33, 0);
        let mut new_orders = 0;
        while b.try_take(0, false) {
            new_orders += 1;
        }
        // 60 − 19.8 reserved → 40 new orders at most.
        assert_eq!(new_orders, 40);
        let mut renewals = 0;
        while b.try_take(0, true) {
            renewals += 1;
        }
        assert_eq!(renewals, 20);
        // A 100% reserve serves renewals only.
        let mut r = TokenBucket::per_3h(10, 100, 0);
        assert!(!r.try_take(0, false));
        assert!(r.try_take(0, true));
    }

    /// Review (TLS M2): a platform-side failure — resolver outage, DNS provider or CA
    /// trouble — must never strand a tenant wildcard. Only strikes count toward give-up;
    /// plain failures still back off.
    #[test]
    fn only_strikes_count_toward_give_up() {
        let mut book = IssueHealthBook::default();
        let h = "*.play.develup.win";
        let mut now = 1_000_000u64;
        for _ in 0..(WILDCARD_MAX_FAILURES * 4) {
            assert!(book.begin(h, now));
            assert!(!book.fail(h, now, false), "a transient failure gave up");
            assert!(!book.due(h, now), "a transient failure must still back off");
            now += ISSUE_BACKOFF_MAX;
        }
        // Tenant-caused failures after a long transient streak get the full allowance.
        for n in 1..=WILDCARD_MAX_FAILURES {
            assert!(book.begin(h, now));
            assert_eq!(book.fail(h, now, true), n == WILDCARD_MAX_FAILURES);
            now += ISSUE_BACKOFF_MAX;
        }
        // Old books (no `strikes`) still load.
        let old: IssueHealthBook =
            serde_json::from_str(r#"{"x.example.com":{"failures":3,"next_attempt":5,"gave_up":false,"blocked_until":null}}"#)
                .unwrap();
        assert_eq!(old.0["x.example.com"].strikes, 0);
    }

    /// M4 review: a failing platform cert (`mx.`, `*.db`) retried every 5-min reconcile tick
    /// would make 12 failed validations an hour, past Let's Encrypt's 5 per hostname, and
    /// lock the MX cert out. Under the backoff it makes 4, and a success clears it.
    #[tokio::test]
    async fn a_failing_platform_cert_stays_under_five_attempts_an_hour() {
        let book = Mutex::new(IssueHealthBook::default());
        let dirty = AtomicBool::new(false);
        let attempts = std::cell::Cell::new(0u32);
        let t0 = 1_000_000u64;
        for tick in 0..12u64 {
            let now = t0 + tick * 5 * 60;
            let r = platform_order(&book, &dirty, "mx.jkbase.app", || now, async {
                attempts.set(attempts.get() + 1);
                Err(anyhow::anyhow!("validation failed"))
            })
            .await;
            assert!(r.is_none_or(|r| r.is_err()));
        }
        assert_eq!(attempts.get(), 4, "attempts at 0, 5, 15 and 35 min");
        assert!(dirty.load(Ordering::Acquire), "the backoff persists");
        // Never a give-up, and keyed apart from any tenant host of the same name.
        {
            let b = book.lock().unwrap();
            assert!(b.stopped("platform:mx.jkbase.app", t0).is_none());
            assert!(b.due("mx.jkbase.app", t0));
        }
        let later = t0 + 24 * 3600;
        let ok = platform_order(&book, &dirty, "mx.jkbase.app", || later, async { Ok(()) }).await;
        assert!(matches!(ok, Some(Ok(()))));
        assert!(book.lock().unwrap().due("platform:mx.jkbase.app", later));
    }

    /// Review (TLS M1): an order finishing after its host was removed must free the
    /// host's slot, or a re-add could never issue again until a restart.
    #[test]
    fn an_order_outliving_its_host_frees_the_slot() {
        let mut book = IssueHealthBook::default();
        let h = "x.example.com";
        assert!(book.begin(h, 10));
        book.reset(h); // forget_cert during the order: stays deduped…
        assert!(!book.due(h, 10));
        book.reset(h); // …the finishing order's own forget_cert…
        book.succeed(h); // …then it frees the slot.
        assert!(book.due(h, 10) && book.begin(h, 10));
    }
}

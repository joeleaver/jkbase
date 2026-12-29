//! Slow reads charged as they cost (design, "Metering, quota and money"): an object still on
//! local disk by the bytes served, a moved one by the bytes fetched from the provider.
//!
//! **Two parts, never overlapping.** The gate charges a read's Content-Length before the status
//! line, against the cap ([`SlowReadMonths::charge`]): the plaintext the client is sent. A
//! remote read fetches whole sealed chunks (tags, a partial chunk at each end, and whatever a
//! copy sent before it failed), so the reader reports each fetch with the plaintext it
//! delivered, and only the difference, `fetched − delivered`, is added
//! ([`SlowReadMonths::record`]). A read that completes is charged exactly what the providers
//! sent; a local read is charged its length; a client that hangs up is still charged its full
//! length (over-, never under-counted). A read refused at the gate is charged what it fetched,
//! delivered or not: the provider has billed it.
//!
//! **Attribution.** The reader belongs to the project's store, not to a request, so a request
//! runs in a [`ReadScope`]: the engine's first window (fetched before the gate decides) and
//! every later window (fetched as the response body is polled) report into it, and the scope
//! settles its difference once, when the body is dropped ([`metered`]). A fetch outside any
//! scope is recorded at once.
//!
//! **No fetch the cap will refuse.** Before the gate runs, the scope holds the request to what
//! is left of the month's cap. A remote read longer than that is refused before any byte is
//! fetched ([`ReadMeter::admit`]), and the gate answers the cap's own `403`: a tenant at its cap
//! can't make the host pay for retrievals one window at a time.

use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use futures_util::Stream;
use jkbase_control::store::{Store, month_start_epoch};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tracing::warn;

use super::SlowRefusal;
use crate::objectstore_service::request::now_secs;
use crate::slow_remote::reader::ReadMeter;

/// A project's slow-read bytes for one UTC month.
#[derive(Debug, Clone, Copy)]
struct Month {
    start: u64,
    used: u64,
}

/// This month's slow-read figure per project: seeded once from the usage table, then kept here
/// under one lock that both checks and charges, so concurrent reads can't together pass a cap.
/// This process is the only writer of slow-read usage.
pub(in crate::objectstore_service) struct SlowReadMonths {
    control: Store,
    months: Mutex<HashMap<String, Month>>,
}

/// Why [`SlowReadMonths::charge`] refused.
pub(in crate::objectstore_service) enum ChargeRefused {
    /// The charge would pass the cap.
    OverCap,
    /// The month's figure can't be read.
    Unavailable(SlowRefusal),
}

impl SlowReadMonths {
    pub(in crate::objectstore_service) fn new(control: Store) -> Self {
        Self {
            control,
            months: Mutex::new(HashMap::new()),
        }
    }

    /// `project_id`'s figure this month, seeded from the usage table if not yet held.
    fn used(
        &self,
        m: &mut HashMap<String, Month>,
        project_id: &str,
        start: u64,
    ) -> Result<u64, SlowRefusal> {
        if let Some(e) = m.get(project_id)
            && e.start == start
        {
            return Ok(e.used);
        }
        match self.control.sum_month_to_date(project_id, start) {
            Ok(mtd) => Ok(mtd.slow_read_bytes),
            Err(e) => {
                warn!(project = %project_id, error = %e, "slow reads: usage unreadable");
                Err(SlowRefusal::unavailable(
                    "the slow-tier read quota can't be checked; try again later",
                ))
            }
        }
    }

    /// Charge `bytes` to `project_id` unless that passes `cap`.
    pub(in crate::objectstore_service) fn charge(
        &self,
        project_id: &str,
        cap: u64,
        bytes: u64,
    ) -> Result<(), ChargeRefused> {
        let now = now_secs();
        let start = month_start_epoch(now);
        {
            let mut m = self.months.lock().unwrap_or_else(|p| p.into_inner());
            let used = self
                .used(&mut m, project_id, start)
                .map_err(ChargeRefused::Unavailable)?;
            let after = used.saturating_add(bytes);
            let fits = after <= cap;
            let used = if fits { after } else { used };
            m.insert(project_id.to_string(), Month { start, used });
            if !fits {
                return Err(ChargeRefused::OverCap);
            }
        }
        self.persist(project_id, now, bytes);
        Ok(())
    }

    /// Add `bytes` a provider already sent for `project_id`, past any cap: they are billed
    /// whether or not the read went on.
    pub(in crate::objectstore_service) fn record(&self, project_id: &str, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let now = now_secs();
        let start = month_start_epoch(now);
        {
            let mut m = self.months.lock().unwrap_or_else(|p| p.into_inner());
            // Not held: the next seed reads the usage table, which has it by then.
            if let Some(e) = m.get_mut(project_id)
                && e.start == start
            {
                e.used = e.used.saturating_add(bytes);
            }
        }
        self.persist(project_id, now, bytes);
    }

    /// What is left of `cap` this month; `None` if the figure can't be read (the gate decides).
    pub(in crate::objectstore_service) fn remaining(
        &self,
        project_id: &str,
        cap: u64,
    ) -> Option<u64> {
        let start = month_start_epoch(now_secs());
        let mut m = self.months.lock().unwrap_or_else(|p| p.into_inner());
        let used = self.used(&mut m, project_id, start).ok()?;
        m.insert(project_id.to_string(), Month { start, used });
        Some(cap.saturating_sub(used))
    }

    /// Drop `project_id`'s figure (its store was evicted; a recreated project seeds afresh).
    pub(in crate::objectstore_service) fn forget(&self, project_id: &str) {
        self.months
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(project_id);
    }

    fn persist(&self, project_id: &str, now: u64, bytes: u64) {
        if let Err(e) = self.control.add_slow_read_usage(project_id, now, bytes) {
            // Counted here for the cap all the same; the bill misses it, which the log shows.
            warn!(project = %project_id, bytes, error = %e, "slow reads: usage not recorded");
        }
    }
}

/// One request's remote fetches, between the reader and the gate.
pub(in crate::objectstore_service) struct ReadScope {
    /// The month's cap a read is held to before the gate has charged it; `u64::MAX` once the
    /// gate has (later windows are covered). What is left of it is looked up only when a remote
    /// read asks, so a request for a local object never reads the month's figure.
    cap: AtomicU64,
    fetched: AtomicU64,
    delivered: AtomicU64,
    /// A read was refused by the cap, unfetched.
    refused: AtomicBool,
}

impl ReadScope {
    /// A scope whose remote reads must fit in what is left of `cap` this month.
    pub(in crate::objectstore_service) fn new(cap: u64) -> Arc<Self> {
        Arc::new(Self {
            cap: AtomicU64::new(cap),
            fetched: AtomicU64::new(0),
            delivered: AtomicU64::new(0),
            refused: AtomicBool::new(false),
        })
    }

    /// The gate has charged the read: later reads in this scope are covered.
    pub(in crate::objectstore_service) fn lift_limit(&self) {
        self.cap.store(u64::MAX, Ordering::SeqCst);
    }

    pub(in crate::objectstore_service) fn was_refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }

    /// (fetched, delivered) so far, and start counting afresh.
    pub(in crate::objectstore_service) fn take(&self) -> (u64, u64) {
        (
            self.fetched.swap(0, Ordering::SeqCst),
            self.delivered.swap(0, Ordering::SeqCst),
        )
    }
}

tokio::task_local! {
    static SCOPE: Arc<ReadScope>;
}

/// Run `fut` (the engine's handling of one request) with its reads reporting to `scope`.
pub(in crate::objectstore_service) async fn in_scope<F: std::future::Future>(
    scope: Arc<ReadScope>,
    fut: F,
) -> F::Output {
    SCOPE.scope(scope, fut).await
}

/// The meter one project's [`RemoteSegments`](crate::slow_remote::reader::RemoteSegments)
/// reports to.
pub(in crate::objectstore_service) struct ProjectReadMeter {
    pub(in crate::objectstore_service) project_id: String,
    pub(in crate::objectstore_service) months: Arc<SlowReadMonths>,
}

impl ReadMeter for ProjectReadMeter {
    fn admit(&self, len: u64) -> bool {
        SCOPE
            .try_with(|s| {
                let cap = s.cap.load(Ordering::SeqCst);
                // An unreadable figure admits nothing: the gate refuses the read anyway.
                let ok = cap == u64::MAX
                    || self
                        .months
                        .remaining(&self.project_id, cap)
                        .is_some_and(|left| len <= left);
                if !ok {
                    s.refused.store(true, Ordering::SeqCst);
                }
                ok
            })
            .unwrap_or(true)
    }

    fn fetched(&self, fetched: u64, delivered: u64) {
        let in_scope = SCOPE
            .try_with(|s| {
                s.fetched.fetch_add(fetched, Ordering::SeqCst);
                s.delivered.fetch_add(delivered, Ordering::SeqCst);
            })
            .is_ok();
        if !in_scope {
            self.months
                .record(&self.project_id, fetched.saturating_sub(delivered));
        }
    }
}

/// `resp` with its body polled inside `scope`; once the body is dropped (sent, or the client
/// went away), what its windows fetched beyond what they delivered is recorded.
pub(in crate::objectstore_service) fn metered(
    resp: Response,
    scope: Arc<ReadScope>,
    months: Arc<SlowReadMonths>,
    project_id: &str,
) -> Response {
    let settle = settle(scope.clone(), months, project_id);
    resp.map(|body| {
        Body::from_stream(Metered {
            inner: Box::pin(body.into_data_stream()),
            scope,
            _settle: settle,
        })
    })
}

type DataStream = Pin<Box<dyn Stream<Item = Result<Bytes, axum::Error>> + Send>>;

struct Metered {
    inner: DataStream,
    scope: Arc<ReadScope>,
    _settle: Settle,
}

impl Stream for Metered {
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let scope = self.scope.clone();
        SCOPE.sync_scope(scope, || self.inner.as_mut().poll_next(cx))
    }
}

/// What records the difference of `scope`, its length being charged, once dropped.
pub(in crate::objectstore_service) fn settle(
    scope: Arc<ReadScope>,
    months: Arc<SlowReadMonths>,
    project_id: &str,
) -> Settle {
    Settle {
        scope,
        months,
        project_id: project_id.to_string(),
    }
}

/// Records the scope's difference when the body goes.
pub(in crate::objectstore_service) struct Settle {
    scope: Arc<ReadScope>,
    months: Arc<SlowReadMonths>,
    project_id: String,
}

impl Drop for Settle {
    fn drop(&mut self) {
        let (fetched, delivered) = self.scope.take();
        self.months
            .record(&self.project_id, fetched.saturating_sub(delivered));
    }
}

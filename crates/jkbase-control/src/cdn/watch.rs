//! The timer: every zone in use looked at every minute or so, the others every hour, each on its
//! own.

use super::held::why_held;
use super::rest::at_rest;
use super::*;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Zones looked at at once. Well above the few a slow provider keeps, or one zone's slowness would
/// put off another's cut-off.
const AT_ONCE: usize = 32;
/// How often a zone without traffic is looked at.
const REST_SECS: u64 = 300;
/// The same for zones at rest, apart: hundreds of them must not put off a cut-off.
const AT_REST_AT_ONCE: usize = 4;
/// How often a zone at rest is compared with its record. One that failed: after [`REST_SECS`].
const AT_REST_SECS: u64 = 3600;

pub(super) struct Watch {
    slots: Semaphore,
    at_rest_slots: Semaphore,
    /// Zones a look is under way at, or waits for a slot, and whether it is one at rest: a zone
    /// switched on doesn't wait for that.
    looking: Mutex<HashSet<(u64, bool)>>,
    /// When each zone at rest was last looked at, and for how long that will do. In memory: after
    /// a start, which may follow a restore, all are looked at.
    looked: Mutex<HashMap<u64, (u64, u64)>>,
    /// When the hold was last reported.
    alarmed: Mutex<Option<u64>>,
}

impl Watch {
    /// Look at every zone at the next pass.
    pub fn forget(&self) {
        lock(&self.looked).clear();
    }
}

impl Default for Watch {
    fn default() -> Self {
        Self {
            slots: Semaphore::new(AT_ONCE),
            at_rest_slots: Semaphore::new(AT_REST_AT_ONCE),
            looking: Default::default(),
            looked: Default::default(),
            alarmed: Default::default(),
        }
    }
}

/// One look, until dropped.
struct Look {
    cdn: Arc<Cdn>,
    zone_id: u64,
    at_rest: bool,
}

impl Look {
    /// `None`: the last one isn't over yet.
    fn begin(cdn: &Arc<Cdn>, zone_id: u64, at_rest: bool) -> Option<Self> {
        let new = lock(&cdn.watch.looking).insert((zone_id, at_rest));
        new.then(|| Self {
            cdn: cdn.clone(),
            zone_id,
            at_rest,
        })
    }

    async fn look(self, now: u64) {
        let watch = &self.cdn.watch;
        let slots = match self.at_rest {
            true => &watch.at_rest_slots,
            false => &watch.slots,
        };
        let _slot = slots.acquire().await;
        // Its trouble is on record and in the log.
        let done = self.cdn.advance(self.zone_id, now).await;
        if self.at_rest {
            let good_for = if done.is_ok() && self.cdn.may_give().is_ok() {
                AT_REST_SECS
            } else {
                REST_SECS
            };
            lock(&watch.looked).insert(self.zone_id, (now, good_for));
        }
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        lock(&self.cdn.watch.looking).remove(&(self.zone_id, self.at_rest));
    }
}

impl Cdn {
    /// Look at every zone on record now, and at those in use `every` so often. It bounds how much
    /// is sent past a budget, along with how late the provider's figures are. A pass doesn't wait
    /// for the last one: a zone the provider is slow about is left out of it, and holds up no other.
    pub async fn run(self: Arc<Self>, every: Duration) {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.begin_pass(crate::auth::timestamp()).detach_all();
        }
    }

    /// One pass, to its end.
    pub async fn pass(self: &Arc<Self>, now: u64) {
        let mut looks = self.begin_pass(now);
        while let Some(look) = looks.join_next().await {
            if let Err(e) = look {
                tracing::error!("cdn: looking at a zone broke off: {e}");
            }
        }
    }

    fn begin_pass(self: &Arc<Self>, now: u64) -> JoinSet<()> {
        let mut looks = JoinSet::new();
        self.report_hold(now);
        if let Err(e) = self.store.cdn_keep_alarms() {
            tracing::error!(error = %e, "cdn: can't put the alarms on record");
        }
        match self.store.cdn_retire_orphans(now) {
            Ok(0) => {}
            Ok(n) => tracing::warn!(
                zones = n,
                "cdn: taking zones of deleted projects out of use"
            ),
            Err(e) => tracing::error!(error = %e, "cdn: can't look for deleted projects' zones"),
        }
        let (zones, bad) = match self.store.cdn_zones_and_damaged() {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "cdn: ALARM: can't read the zones; only the provider's caps hold");
                return looks;
            }
        };
        for (zone_id, project_id) in bad {
            tracing::error!(
                zone_id,
                ?project_id,
                "cdn: ALARM: a zone's row can't be read, so nobody watches it; \
                only the provider's cap holds it"
            );
        }
        for row in zones {
            let resting = at_rest(&row.state);
            let due = match &row.state {
                _ if resting => (lock(&self.watch.looked).get(&row.zone_id))
                    .is_none_or(|(at, good_for)| now.abs_diff(*at) >= *good_for),
                CdnZoneState::Assigned(a) => !self.is_kept(row.zone_id, a) || !self.resting(a, now),
                _ => true,
            };
            if due && let Some(look) = Look::begin(self, row.zone_id, resting) {
                looks.spawn(look.look(now));
            }
        }
        looks
    }

    /// Say that the CDN is held, now and then, and try to end what can end by itself.
    fn report_hold(&self, now: u64) {
        if let Err(e) = self.store.cdn_mend_mark() {
            tracing::error!(error = %e, "cdn: ALARM: can't read the mark in the control store");
        }
        let why = match self.store.cdn_hold() {
            Ok(CdnHold::No) => return,
            Ok(hold) => why_held(&hold).unwrap_or_default().to_string(),
            Err(e) => format!("whether the CDN is held can't be read: {e:#}"),
        };
        let mut last = lock(&self.watch.alarmed);
        if last.is_none_or(|at| now.abs_diff(at) >= REST_SECS) {
            *last = Some(now);
            tracing::error!(
                "cdn: ALARM: {why} (docs/cdn-operations.md, \"After restoring the control store\")"
            );
        }
    }

    /// Nothing moved in it for an hour and nothing is wrong: it is looked at less often, for the
    /// account's API limits. One past half its budget never rests.
    fn resting(&self, a: &CdnAssignment, now: u64) -> bool {
        let ago = |t: Option<u64>| t.and_then(|t| now.checked_sub(t));
        let quiet = a.phase == CdnPhase::Serving
            && a.waiting_for.is_none()
            && a.failing.is_none()
            && ago(a.figures.last().map(|f| f.from_unix)).is_some_and(|s| s > 3600)
            && ago(a.usage_read_unix).is_some_and(|s| s < REST_SECS);
        quiet
            && match (
                self.store.cdn_budget(&a.owner),
                self.store.cdn_spent(&a.owner, now),
            ) {
                (Ok(Some(b)), Ok(spent)) => spent.used_bytes() < b.bytes / 2,
                _ => false,
            }
    }
}

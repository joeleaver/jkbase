//! The timer: every zone in use looked at every minute or so, each on its own.

use super::*;
use jkbase_cdn::CdnError;
use std::collections::HashSet;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Zones looked at at once. Well above the few a slow provider keeps, or one zone's slowness would
/// put off another's cut-off.
const AT_ONCE: usize = 32;
/// How often a zone without traffic is looked at.
const REST_SECS: u64 = 300;
/// How often the free zones are compared with the provider.
const POOL_LOOK_SECS: u64 = 3600;

pub(super) struct Watch {
    slots: Arc<Semaphore>,
    /// Zones a look is under way at, or waits for a slot.
    looking: Mutex<HashSet<u64>>,
    /// When the free zones were last compared, all of them.
    pool_look: Mutex<Option<u64>>,
}

impl Default for Watch {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(AT_ONCE)),
            looking: Default::default(),
            pool_look: Default::default(),
        }
    }
}

/// One look, until dropped. 0, which is no zone, stands for the pool.
struct Look(Arc<Cdn>, u64);

impl Look {
    /// `None`: the last one isn't over yet.
    fn begin(cdn: &Arc<Cdn>, id: u64) -> Option<Self> {
        let new = lock(&cdn.watch.looking).insert(id);
        new.then(|| Self(cdn.clone(), id))
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        lock(&self.0.watch.looking).remove(&self.1);
    }
}

impl Cdn {
    /// Look at every zone in use, now and `every` so often. It bounds how much is sent past a
    /// budget, along with how late the provider's figures are. A pass doesn't wait for the last
    /// one: a zone the provider is slow about is left out of it, and holds up no other.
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
        match self.store.cdn_retire_orphans(now) {
            Ok(0) => {}
            Ok(n) => tracing::warn!(
                zones = n,
                "cdn: taking zones of deleted projects out of use"
            ),
            Err(e) => tracing::error!(error = %e, "cdn: can't look for deleted projects' zones"),
        }
        let read = (self.store.cdn_zones())
            .and_then(|zones| Ok((zones, self.store.cdn_unreadable_zones()?)));
        let (zones, bad) = match read {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "cdn: ALARM: can't read the zones; only the provider's caps hold");
                return looks;
            }
        };
        for zone_id in bad {
            tracing::error!(
                zone_id,
                "cdn: ALARM: a zone's row can't be read, so nobody watches it; \
                only the provider's cap holds it"
            );
        }
        let used = zones.iter().filter(|r| match &r.state {
            CdnZoneState::Assigned(a) => !self.resting(a, now),
            CdnZoneState::Retiring(_) => true,
            CdnZoneState::Free | CdnZoneState::Parked { .. } => false,
        });
        for row in used {
            if let Some(look) = Look::begin(self, row.zone_id) {
                looks.spawn(async move {
                    let _slot = look.0.watch.slots.acquire().await;
                    // Its trouble is on record and in the log.
                    let _ = look.0.advance(look.1, now).await;
                });
            }
        }
        let free = zones.iter().filter(|r| r.state == CdnZoneState::Free);
        let free: Vec<u64> = free.map(|r| r.zone_id).collect();
        let last = *lock(&self.watch.pool_look);
        if last.is_none_or(|l| now.abs_diff(l) >= POOL_LOOK_SECS)
            && let Some(look) = Look::begin(self, 0)
        {
            looks.spawn(async move {
                if look.0.compare_free(free, now).await {
                    *lock(&look.0.watch.pool_look) = Some(now);
                }
            });
        }
        looks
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
                (Ok(Some(b)), Ok(spent)) => spent < b.bytes / 2,
                _ => false,
            }
    }

    /// Read the zones our records call free, and put aside those that aren't. After an older
    /// control store was restored, one given out since the copy may be serving, and nobody meters
    /// it. Nothing is changed at the provider: whose it is, a person has to find out. `false`: not
    /// all could be read.
    async fn compare_free(&self, free: Vec<u64>, now: u64) -> bool {
        let mut all = true;
        for zone_id in free {
            let Some(zone) = ZoneId::new(zone_id) else {
                continue;
            };
            let why = match self.provider.read(zone, None).await {
                Ok(z) => match z.unused() {
                    Ok(()) => continue,
                    Err(why) => why,
                },
                Err(CdnError::NotFound { .. }) => "the provider has no such zone".into(),
                Err(e) => {
                    tracing::warn!(%zone, "cdn: a free zone can't be compared with our records: {e}");
                    all = false;
                    continue;
                }
            };
            match self.store.cdn_park_free(zone_id, &why, now) {
                Ok(true) => tracing::error!(%zone, "cdn: ALARM: our records call a zone free that \
                    isn't ({why}); it is parked. If it serves, nobody meters it \
                    (docs/cdn-operations.md, \"After restoring the control store\")"),
                // A project took it meanwhile, and that looks at it too.
                Ok(false) => {}
                Err(e) => {
                    tracing::error!(%zone, error = %e, "cdn: can't park a zone that isn't free");
                    all = false;
                }
            }
        }
        all
    }
}

//! The CDN: which project's files go through which zone, and what that may cost
//! (docs/static-edge-cdn-design.md, "The CDN"; docs/cdn-operations.md).
//!
//! The control store says what should be; this makes the provider match it, one zone at a time
//! ([`Cdn::advance`]). There is one way through, whether it is a deploy, a changed budget, a
//! delete or the timer that asks: read where the zone is, do the next step, read back that it
//! holds, record it. So a crash, a lost answer or two callers at once only mean that a step is
//! done again.
//!
//! - **P0-CDN-5: no hostname before the cap is confirmed**, by a read made after everything else.
//! - **P0-CDN-6: every zone's cap at the provider is what its project has left this month.** It
//!   holds with this server stopped or its polling failing. The provider cuts off late,
//!   so a budget is no hard limit: [`Cdn::keep`] blocks a zone from its usage figures first, and
//!   what is sent until either happens is billed (docs/cdn-operations.md).
//! - **P0-CDN-7: DNS first.** A hostname comes off a zone only once nobody is told of the zone any
//!   more: another customer of the provider could claim the name and answer in our place.

pub mod pace;
mod purge;
mod retire;
mod seam;
mod setup;
mod spend;
#[cfg(test)]
mod tests;

pub use purge::purge_loop;
pub use retire::DNS_WAIT_SECS;
pub use seam::{FilesAddress, NoFilesAddress, OriginZone};
pub use spend::{pool, set_budget, summary};

use crate::store::{
    CdnAssignment, CdnOwner, CdnPhase, CdnRefusal, CdnZoneRow, CdnZoneState, Store,
};
use futures_util::StreamExt;
use jkbase_cdn::{Cap, CdnProvider, Secret, TokenKey, Wanted, Zone, ZoneId};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;

/// Zones looked at at once, so that one the provider is slow about doesn't hold up the others'
/// cut-off.
const AT_ONCE: usize = 8;
/// How often a zone without traffic is looked at.
const REST_SECS: u64 = 300;
/// Free zones at which the log starts asking for more.
const POOL_LOW: usize = 3;

pub struct Cdn {
    store: Store,
    provider: Arc<dyn CdnProvider>,
    files: Arc<dyn FilesAddress>,
    /// The name zones fetch from. Never a name that DNS sends to a zone.
    origin_host: String,
    /// One pass at a time over each zone.
    busy: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
    /// There is something to purge.
    purges: Notify,
}

/// Why a zone isn't further.
#[derive(Debug)]
pub enum CdnTrouble {
    /// Nothing is wrong; it takes time or something that isn't there yet. The owner is told.
    Waiting(String),
    /// For the operator alone: it may be about the provider's account.
    Failed(String),
}

impl fmt::Display for CdnTrouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Waiting(s) | Self::Failed(s) => f.write_str(s),
        }
    }
}

impl From<jkbase_cdn::CdnError> for CdnTrouble {
    fn from(e: jkbase_cdn::CdnError) -> Self {
        Self::Failed(e.to_string())
    }
}

impl From<anyhow::Error> for CdnTrouble {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(format!("{e:#}"))
    }
}

type Step<T = ()> = Result<T, CdnTrouble>;

fn failed<T>(why: impl Into<String>) -> Step<T> {
    Err(CdnTrouble::Failed(why.into()))
}

impl Cdn {
    pub fn new(
        store: Store,
        provider: Arc<dyn CdnProvider>,
        files: Arc<dyn FilesAddress>,
        origin_host: String,
    ) -> Self {
        Self {
            store,
            provider,
            files,
            origin_host,
            busy: Default::default(),
            purges: Notify::new(),
        }
    }

    /// Enter zones the operator script made. Each is read first: one that has no cap, or that
    /// somebody uses, is refused, as is one on record already. Returns what was wrong, by id.
    pub async fn add_zones(&self, ids: &[u64], now: u64) -> Vec<(u64, String)> {
        let mut refused = Vec::new();
        for &id in ids {
            let add = async {
                let Some(zone) = ZoneId::new(id) else {
                    return Err("not a zone id".to_string());
                };
                let known = |r: anyhow::Result<Option<CdnZoneRow>>| r.map_err(|e| e.to_string());
                if known(self.store.cdn_zone(id))?.is_some() {
                    return Err("it is in the pool's records already".into());
                }
                let read = self.provider.read(zone, None).await;
                read.map_err(|e| e.to_string())?.unused()?;
                match self.store.cdn_add_zone(id, now) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err("it is in the pool's records already".into()),
                    Err(e) => Err(e.to_string()),
                }
            };
            if let Err(why) = add.await {
                refused.push((id, why));
            }
        }
        refused
    }

    /// Put `project_id`'s files on the CDN. `Ok` once a zone is theirs; what is left to do is done
    /// now as far as it goes, and by the timer after that ([`CdnAssignment::waiting_for`]).
    pub async fn switch_on(&self, project_id: &str, now: u64) -> Step<Result<(), CdnRefusal>> {
        // A zone found in use by somebody else is put aside and the next one tried; past a few,
        // the timer goes on.
        for _ in 0..3 {
            let zone = match self.store.cdn_take_zone(project_id, now)? {
                Ok(z) => z,
                Err(refusal) => return Ok(Err(refusal)),
            };
            self.advance(zone, now).await;
            if (self.store.cdn_zone_of(project_id)?).is_some_and(|(z, _)| z == zone) {
                break;
            }
        }
        if self.store.cdn_zone_of(project_id)?.is_none() {
            return Ok(Err(CdnRefusal::PoolEmpty));
        }
        self.warn_if_low()?;
        Ok(Ok(()))
    }

    /// Serve `project_id`'s files from jkbase again. The zone stays theirs, for the next time.
    pub async fn switch_off(&self, project_id: &str, now: u64) -> Step {
        let Some((zone, a)) = self.store.cdn_zone_of(project_id)? else {
            return Ok(());
        };
        self.store.cdn_change(zone, &a.owner, |a| {
            if !matches!(a.phase, CdnPhase::Leaving { .. } | CdnPhase::Off) {
                (a.phase, a.waiting_for) = (
                    CdnPhase::Leaving {
                        dns_clear_unix: None,
                    },
                    None,
                );
            }
        })?;
        self.advance(zone, now).await;
        Ok(())
    }

    /// Take a deleted project's zones out of use, as far as it goes now. `Err` until it is done:
    /// the project's name must not be registered again while a zone still answers to it.
    pub async fn finish_retiring(&self, project_id: &str, now: u64) -> Result<(), String> {
        for zone in retiring(&self.store, project_id).map_err(|e| e.to_string())? {
            self.advance(zone, now).await;
        }
        let left = retiring(&self.store, project_id).map_err(|e| e.to_string())?;
        if left.is_empty() {
            return Ok(());
        }
        Err(format!(
            "CDN zone {} is still being taken out of use",
            left[0]
        ))
    }

    /// Look at every zone in use, now and `every` so often. It bounds how much is sent past a
    /// budget, along with how late the provider's figures are.
    pub async fn run(self: Arc<Self>, every: Duration) {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.pass(crate::auth::timestamp()).await;
        }
    }

    pub async fn pass(&self, now: u64) {
        match self.store.cdn_retire_orphans(now) {
            Ok(0) => {}
            Ok(n) => tracing::warn!(
                zones = n,
                "cdn: taking zones of deleted projects out of use"
            ),
            Err(e) => tracing::error!(error = %e, "cdn: can't look for deleted projects' zones"),
        }
        let zones = match self.store.cdn_zones() {
            Ok(z) => z,
            Err(e) => {
                tracing::error!(error = %e, "cdn: can't read the zones; the provider's caps hold");
                return;
            }
        };
        let used = zones.iter().filter(|r| match &r.state {
            CdnZoneState::Assigned(a) => !self.resting(a, now),
            CdnZoneState::Retiring(_) => true,
            CdnZoneState::Free | CdnZoneState::Parked { .. } => false,
        });
        let ids: Vec<u64> = used.map(|r| r.zone_id).collect();
        futures_util::stream::iter(ids.into_iter().map(|id| self.advance(id, now)))
            .buffer_unordered(AT_ONCE)
            .collect::<()>()
            .await;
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

    /// Take `zone_id` as far as it goes now, and record what stops it.
    pub async fn advance(&self, zone_id: u64, now: u64) {
        let _one_at_a_time = self.lock(zone_id).await;
        let result = self.steps(zone_id, now).await;
        let (waiting, failing) = match result {
            Ok(()) => (None, None),
            Err(CdnTrouble::Waiting(w)) => {
                tracing::info!(zone_id, "cdn: waiting: {w}");
                (Some(w), None)
            }
            Err(CdnTrouble::Failed(w)) => {
                tracing::error!(zone_id, "cdn: {w}");
                (None, Some(w))
            }
        };
        if let Ok(Some(CdnZoneRow {
            state: CdnZoneState::Assigned(a),
            ..
        })) = self.store.cdn_zone(zone_id)
            && (&a.waiting_for, &a.failing) != (&waiting, &failing)
        {
            // Gone meanwhile: nobody to tell.
            let _ = self.store.cdn_change(zone_id, &a.owner, |a| {
                (a.waiting_for, a.failing) = (waiting, failing)
            });
        }
    }

    async fn lock(&self, zone_id: u64) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
            busy.entry(zone_id).or_default().clone()
        };
        lock.lock_owned().await
    }

    async fn steps(&self, zone_id: u64, now: u64) -> Step {
        let Some(zone) = ZoneId::new(zone_id) else {
            return failed("the pool's records hold a zone id that is none");
        };
        // Read under the lock: whoever had it may have finished.
        loop {
            let Some(row) = self.store.cdn_zone(zone_id)? else {
                return Ok(());
            };
            match row.state {
                CdnZoneState::Free | CdnZoneState::Parked { .. } => return Ok(()),
                CdnZoneState::Retiring(t) => return self.retire(zone, &t, now).await,
                CdnZoneState::Assigned(a) => match a.phase {
                    CdnPhase::Taken => self.check_unused(zone, &a, now).await?,
                    CdnPhase::SettingUp => self.set_up(zone, &a, now).await?,
                    CdnPhase::Ready => self.point_here(zone, &a).await?,
                    CdnPhase::Serving => return self.keep(zone, &a, now).await,
                    CdnPhase::Leaving { dns_clear_unix } => {
                        self.leave(zone, &a, dns_clear_unix, now).await?
                    }
                    CdnPhase::Off => return Ok(()),
                },
            }
        }
    }

    fn change(
        &self,
        zone: ZoneId,
        owner: &CdnOwner,
        f: impl FnOnce(&mut CdnAssignment),
    ) -> Step<CdnAssignment> {
        Ok(self.store.cdn_change(zone.get(), owner, f)?)
    }

    fn wanted(&self, zone: ZoneId, a: &CdnAssignment, blocked: bool) -> Step<Wanted> {
        Ok(Wanted {
            origin_host: self.origin_host.clone(),
            origin_secret: Secret::new(a.origin_header(zone.get())),
            token_key: TokenKey::new(&a.token_key.0)
                .ok_or(CdnTrouble::Failed("the zone's token key is damaged".into()))?,
            signed_only: false,
            blocked,
        })
    }

    /// Set the zone's cap if it isn't `cap`, and return the zone as read after that. No other
    /// place sets one.
    async fn confirm_cap(&self, zone: ZoneId, wanted: &Wanted, cap: Cap) -> Step<Zone> {
        let read = self.provider.read(zone, Some(wanted)).await?;
        if read.cap == cap.get() {
            return Ok(read);
        }
        if read.cap == 0 {
            tracing::error!(%zone, "cdn: a zone had no limit at all; setting it again");
        }
        self.provider.set_cap(zone, cap).await?;
        let read = self.provider.read(zone, Some(wanted)).await?;
        if read.cap != cap.get() {
            return failed("the provider didn't keep the zone's monthly cap");
        }
        Ok(read)
    }

    fn warn_if_low(&self) -> Step {
        let free = |r: &&CdnZoneRow| r.state == CdnZoneState::Free;
        let left = self.store.cdn_zones()?.iter().filter(free).count();
        if left < POOL_LOW {
            tracing::warn!(left, "cdn: the zone pool runs low (docs/cdn-operations.md)");
        }
        Ok(())
    }
}

/// `project_id`'s zones that are still on their way out.
pub fn retiring(store: &Store, project_id: &str) -> anyhow::Result<Vec<u64>> {
    let of_it = |r: &CdnZoneRow| matches!(&r.state, CdnZoneState::Retiring(t) if t.owner.project_id == project_id);
    let zones = store.cdn_zones()?;
    Ok(zones
        .iter()
        .filter(|r| of_it(r))
        .map(|r| r.zone_id)
        .collect())
}

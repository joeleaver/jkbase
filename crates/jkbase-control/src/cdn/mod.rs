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
//! - **P0-CDN-8: nothing is written to a zone before it was found unused**
//!   ([`CdnAssignment::checked`]), whatever happens to the project meanwhile.
//! - **P0-CDN-9: wherever visitors may reach a zone, its use is read and held to the budget**:
//!   from before DNS is pointed at it until nobody is sent there any more.
//! - **P0-CDN-10: a record isn't believed without a look at the zone**, whatever its phase: at
//!   start, every hour, and before a stop is reported ([`rest`]).
//! - **P0-CDN-11: after a restore nothing is given out or let go before the platform admin says
//!   so.** Till then only a zone found right at the provider goes on serving ([`held`]).

mod alarms;
mod held;
pub mod pace;
mod purge;
mod rest;
mod retire;
mod seam;
mod setup;
mod spend;
#[cfg(test)]
mod tests;
mod wait;
mod watch;

pub use alarms::alarms_told;
pub use purge::purge_loop;
pub use seam::{FilesAddress, OriginZone, OriginZones};
pub use spend::{pool, set_budget, summary};
pub use wait::DNS_WAIT_SECS;

use crate::store::{
    CdnAlarm, CdnAssignment, CdnHeld, CdnHold, CdnOwner, CdnPhase, CdnRefusal, CdnZoneRow,
    CdnZoneState, Store,
};
use jkbase_cdn::{Cap, CdnProvider, Secret, TokenKey, Wanted, Zone, ZoneId};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Free zones at which the log starts asking for more.
const POOL_LOW: usize = 3;
/// A deleted project's zone that takes longer than this is a failure, whatever it waits for.
const RETIRED_WITHIN_SECS: u64 = 3600;

pub struct Cdn {
    store: Store,
    provider: Arc<dyn CdnProvider>,
    files: Arc<dyn FilesAddress>,
    /// The name zones fetch from. Never a name that DNS sends to a zone.
    origin_host: String,
    /// One pass at a time over each zone.
    busy: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
    dns: wait::DnsWaits,
    watch: watch::Watch,
    /// Zones found right since the start, while the CDN is held ([`held`]).
    kept: Mutex<HashSet<u64>>,
    /// The key has opened a zone of the pool since the start.
    right_account: AtomicBool,
}

/// Why a zone isn't further.
#[derive(Debug)]
pub enum CdnTrouble {
    /// Nothing is wrong; it takes time or something that isn't there yet. The owner is told.
    Waiting(String),
    /// The same, until about this time: nothing but time is missing.
    Until(String, u64),
    /// For the operator alone: it may be about the provider's account.
    Failed(String),
}

impl fmt::Display for CdnTrouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Waiting(s) | Self::Until(s, _) | Self::Failed(s) => f.write_str(s),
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

/// How far a deleted project's zones are out of use. That something failed is an error instead.
#[derive(Debug, PartialEq, Eq)]
pub enum Retired {
    Done,
    /// Nothing is wrong: resolvers may have the old answer until about then.
    Until(u64),
    /// Its zones on record are stopped, but the name isn't let go of while the CDN is held: by the
    /// copy another zone may be free, or not there at all, that was given to it since and answers to
    /// the name.
    Held,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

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
            dns: Default::default(),
            watch: Default::default(),
            kept: Default::default(),
            right_account: Default::default(),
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
            // What stops it is on record for them.
            let _ = self.advance(zone, now).await;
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
    /// While the CDN is held it is stopped at once, as it can't be known when that ends.
    pub async fn switch_off(&self, project_id: &str, now: u64) -> Step {
        let Some((zone, a)) = self.store.cdn_zone_of(project_id)? else {
            return Ok(());
        };
        let line = self.held_line()?;
        self.store.cdn_change(zone, &a.owner, |a| {
            if let Some(line) = line {
                a.held = Some(CdnHeld {
                    line,
                    budget: a.held.filter(|h| h.line == line).and_then(|h| h.budget),
                    away: true,
                });
            }
            if !matches!(a.phase, CdnPhase::Leaving { .. } | CdnPhase::Off) {
                (a.phase, a.waiting_for) = (
                    CdnPhase::Leaving {
                        dns_clear_unix: None,
                    },
                    None,
                );
            }
        })?;
        let _ = self.advance(zone, now).await;
        Ok(())
    }

    /// Take a deleted project's zones out of use, as far as it goes now. The project's name must
    /// not be registered again before it is [`Retired::Done`]: a zone still answers to it.
    pub async fn finish_retiring(&self, project_id: &str, now: u64) -> Result<Retired, String> {
        // One that a server from before the CDN deleted: or the zone would be looked after as if it
        // were still in service. Failing at another project's record must not hold this name.
        if let Err(e) = self.store.cdn_retire_orphans(now) {
            tracing::error!(error = %e, "cdn: can't look for zones of deleted projects");
        }
        let held = self.held_line().map_err(|e| e.to_string())?.is_some();
        let mut until = None;
        for (zone, since) in retiring(&self.store, project_id).map_err(|e| e.to_string())? {
            let what = format!("CDN zone {zone} is still being taken out of use");
            match self.advance(zone, now).await {
                Ok(()) => {}
                Err(CdnTrouble::Until(..) | CdnTrouble::Waiting(_)) if held => {}
                Err(CdnTrouble::Until(_, at))
                    if now.saturating_sub(since) <= RETIRED_WITHIN_SECS =>
                {
                    until = until.max(Some(at));
                }
                Err(CdnTrouble::Failed(why)) => return Err(format!("{what}: {why}")),
                Err(slow) => return Err(format!("{what}, longer than it should take: {slow}")),
            }
        }
        if held {
            return Ok(Retired::Held);
        }
        if let Some(at) = until {
            return Ok(Retired::Until(at));
        }
        match retiring(&self.store, project_id).map_err(|e| e.to_string())? {
            left if left.is_empty() => Ok(Retired::Done),
            left => Err(format!("CDN zone {} is still in use", left[0].0)),
        }
    }

    /// Take `zone_id` as far as it goes now, and record what stops it.
    pub async fn advance(&self, zone_id: u64, now: u64) -> Step {
        let _one_at_a_time = self.lock(zone_id).await;
        let result = self.steps(zone_id, now).await;
        let (waiting, failing) = match &result {
            Ok(()) => (None, None),
            Err(CdnTrouble::Waiting(w) | CdnTrouble::Until(w, _)) => {
                tracing::info!(zone_id, "cdn: waiting: {w}");
                (Some(w.clone()), None)
            }
            Err(CdnTrouble::Failed(w)) => {
                tracing::error!(zone_id, "cdn: {w}");
                (None, Some(w.clone()))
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
        result
    }

    async fn lock(&self, zone_id: u64) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut busy = lock(&self.busy);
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
                CdnZoneState::Free => {
                    if self.unused_or_parked(zone, now).await? {
                        return Ok(());
                    }
                }
                CdnZoneState::Parked { gone: true, .. } => return Ok(()),
                CdnZoneState::Parked { .. } => return self.parked(zone).await,
                CdnZoneState::Retiring(t) => return self.retire(zone, &t, now).await,
                // P0-CDN-8: past here everything writes.
                CdnZoneState::Assigned(a) if !a.checked => match a.phase {
                    CdnPhase::Off => {
                        if self.unused_or_parked(zone, now).await? {
                            return Ok(());
                        }
                    }
                    // Nothing of ours is in it to take out.
                    CdnPhase::Leaving { .. } => self.go(zone, &a, CdnPhase::Off)?,
                    _ => self.check_unused(zone, &a, now).await?,
                },
                CdnZoneState::Assigned(a) => {
                    if let Some(line) = self.held_line()? {
                        return self.hold(zone, &a, line, now).await;
                    }
                    match a.phase {
                        CdnPhase::Taken => self.go(zone, &a, CdnPhase::SettingUp)?,
                        CdnPhase::SettingUp => self.set_up(zone, &a, now).await?,
                        CdnPhase::Ready => self.make_public(zone, &a, now).await?,
                        CdnPhase::Serving => return self.keep(zone, &a, now).await,
                        CdnPhase::Leaving { dns_clear_unix } => {
                            self.leave(zone, &a, dns_clear_unix, now).await?
                        }
                        CdnPhase::Off => {
                            let read = self.shut(zone, &a, now).await?;
                            if read.is_some_and(|z| z.closed()) {
                                return Ok(());
                            }
                            // It was on since this record was made, and DNS may lead there: out of
                            // service the same way as ever.
                            let leaving = CdnPhase::Leaving {
                                dns_clear_unix: None,
                            };
                            self.go(zone, &a, leaving)?
                        }
                    }
                }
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

    /// Set the zone's cap if it isn't `cap`, and return the zone as read after that. Only
    /// [`Cdn::stop`] sets one too.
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

/// `project_id`'s zones that are still on their way out, and since when. An error while the row
/// of one can't be read: the name must stay taken then.
pub fn retiring(store: &Store, project_id: &str) -> anyhow::Result<Vec<(u64, u64)>> {
    let (rows, bad) = store.cdn_zones_and_damaged()?;
    if let Some((zone, _)) = (bad.iter()).find(|(_, of)| of.as_deref() == Some(project_id)) {
        anyhow::bail!(
            "the record of its CDN zone {zone} is damaged: the platform admin has to set the zone \
             aside (docs/cdn-operations.md, \"Damaged records\")"
        );
    }
    let of_it = |r: &CdnZoneRow| match &r.state {
        CdnZoneState::Retiring(t) if t.owner.project_id == project_id => {
            Some((r.zone_id, t.since_unix))
        }
        // Deleted by a server from before the CDN ([`Store::cdn_retire_orphans`]).
        CdnZoneState::Assigned(a) if a.owner.project_id == project_id => {
            Some((r.zone_id, a.taken_unix))
        }
        _ => None,
    };
    Ok(rows.iter().filter_map(of_it).collect())
}

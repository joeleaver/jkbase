//! Zones that by our records serve nobody: free, parked, switched off, not set up yet. **The
//! records can be wrong**: a copy of the store from before the zone was opened was restored, or a
//! person changed the zone. So each is read like one in service, and P0-CDN-10 holds:
//!
//! - One that does more than its record allows is stopped if it is surely ours, and otherwise left
//!   alone and reported at every look.
//! - **Surely ours** is a zone found unused when it was taken ([`CdnAssignment::checked`]) that
//!   holds the token key made for it then. The record alone proves nothing here, as it is what is
//!   in doubt.
//! - A stop is reported only on the strength of a read made for that report.

use super::held::in_doubt;
use super::*;
use futures_util::future::join_all;
use jkbase_cdn::CdnError;
use std::sync::atomic::Ordering;

/// Zones on record tried to tell whether the key is for the right account.
const TRIED: usize = 10;
/// Zones read at once for a report.
const READ_AT_ONCE: usize = 8;
/// All of them together, which whoever stops a project waits for.
const READ_WITHIN: Duration = Duration::from_secs(60);

/// By its record nothing is done with the zone, so only a look finds out.
pub(super) fn at_rest(state: &CdnZoneState) -> bool {
    match state {
        CdnZoneState::Free | CdnZoneState::Parked { .. } => true,
        CdnZoneState::Assigned(a) => a.phase == CdnPhase::Off,
        CdnZoneState::Retiring(_) => false,
    }
}

impl Cdn {
    /// The zone now. `None`: the provider has it no more. That is believed only of the account our
    /// pool is in: with another's key every zone is missing, while all of them serve.
    pub(super) async fn look(&self, zone: ZoneId, wanted: Option<&Wanted>) -> Step<Option<Zone>> {
        match self.provider.read(zone, wanted).await {
            Ok(z) => {
                self.right_account.store(true, Ordering::Relaxed);
                Ok(Some(z))
            }
            Err(CdnError::NotFound { .. }) if self.is_right_account(zone).await? => Ok(None),
            Err(CdnError::NotFound { .. }) => failed(
                "the provider has no such zone, nor any other on record that was tried: is the \
                 key another account's?",
            ),
            Err(e) => Err(e.into()),
        }
    }

    /// The key has opened a zone on record other than `but`. The key is read at start only, so
    /// once is enough.
    async fn is_right_account(&self, but: ZoneId) -> Step<bool> {
        if self.right_account.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let mut rows = self.store.cdn_zones()?;
        let gone = |r: &CdnZoneRow| matches!(r.state, CdnZoneState::Parked { gone: true, .. });
        rows.retain(|r| r.zone_id != but.get() && !gone(r));
        // Parked ones may be deleted.
        rows.sort_by_key(|r| matches!(r.state, CdnZoneState::Parked { .. }));
        for zone in rows
            .iter()
            .take(TRIED)
            .filter_map(|r| ZoneId::new(r.zone_id))
        {
            if self.provider.read(zone, None).await.is_ok() {
                self.right_account.store(true, Ordering::Relaxed);
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Why a zone that was never ours to change can't be taken, if so.
    pub(super) async fn why_used(&self, zone: ZoneId) -> Step<Option<String>> {
        Ok(match self.look(zone, None).await? {
            Some(z) => z.unused().err(),
            None => Some("the provider has no such zone".into()),
        })
    }

    /// Look at a zone nobody has used by our records, and put it aside if somebody has. Nothing is
    /// changed at the provider: whose it is, a person has to find out. `true`: it is unused.
    pub(super) async fn unused_or_parked(&self, zone: ZoneId, now: u64) -> Step<bool> {
        let Some(why) = self.why_used(zone).await? else {
            return Ok(true);
        };
        // Unless a project took it meanwhile, and that looks at it too.
        if self.store.cdn_park_unchecked(zone.get(), &why, now)? {
            self.store.cdn_alarm(CdnAlarm::NotSurelyOurs);
            tracing::error!(%zone, "cdn: ALARM: our records call a zone free that isn't ({why}); \
                it is parked (docs/cdn-operations.md, \"After restoring the control store\")");
        }
        Ok(false)
    }

    /// A parked zone: its secrets are gone from the record, so whose it is can't be told. Once the
    /// provider has it no more, it is looked at no more.
    pub(super) async fn parked(&self, zone: ZoneId) -> Step {
        match self.look(zone, None).await? {
            None => self.store.cdn_parked_gone(zone.get()).map(drop)?,
            Some(z) if !z.serves_nobody() => {
                self.store.cdn_alarm(CdnAlarm::NotSurelyOurs);
                return failed(format!(
                    "ALARM: zone {zone} is out of use by our records, but isn't blocked, and \
                     nobody meters it. It may not be ours, so it was left alone: look at it"
                ));
            }
            Some(_) => {}
        }
        Ok(())
    }

    /// Make sure that a zone of ours that isn't in service refuses every request, and count what
    /// it delivered. Returns it as it was found; `None`: it is gone.
    pub(super) async fn shut(
        &self,
        zone: ZoneId,
        a: &CdnAssignment,
        now: u64,
    ) -> Step<Option<Zone>> {
        let wanted = self.wanted(zone, a, true)?;
        let Some(read) = self.look(zone, Some(&wanted)).await? else {
            return Ok(None);
        };
        if read.unused().is_ok() {
            return Ok(Some(read));
        }
        if in_doubt(&read) {
            return self.left_alone(zone);
        }
        if !read.serves_nobody() {
            tracing::error!(%zone, "cdn: a zone was open that by our records isn't in service; stopping it");
            // Its cap stays if the block works, for the setting up that may follow.
            self.stop(zone, Cap::at_most(read.cap)).await?;
        }
        self.count(zone, now).await;
        Ok(Some(read))
    }

    /// Read what a zone that isn't in service delivered, for the bill. That is no reason to stop
    /// at.
    pub(super) async fn count(&self, zone: ZoneId, now: u64) {
        if let Err(e) = self.poll_figures(zone, now).await {
            tracing::warn!(%zone, "cdn: the usage of a zone not in service can't be read: {e}");
        }
    }

    /// Before saying that a project is stopped: no zone at rest serves. One could be this
    /// project's, given to it after the copy that our records are from.
    pub(super) async fn none_astray(&self, now: u64) -> Step {
        let mut wrong: Vec<String> = (self.store.cdn_unreadable_zones()?.iter())
            .map(|(z, _)| format!("the record of zone {z} can't be read"))
            .collect();
        let rows = self.store.cdn_zones()?;
        let ids: Vec<u64> = (rows.iter().filter(|r| at_rest(&r.state)))
            .map(|r| r.zone_id)
            .collect();
        let looks = async {
            for some in ids.chunks(READ_AT_ONCE) {
                let looks = join_all(some.iter().map(|z| self.advance(*z, now))).await;
                for e in looks.into_iter().filter_map(Result::err) {
                    if let CdnTrouble::Failed(why) = e {
                        wrong.push(why);
                    }
                }
            }
        };
        if tokio::time::timeout(READ_WITHIN, looks).await.is_err() {
            wrong.push("reading them all took too long".into());
        }
        if wrong.is_empty() {
            return Ok(());
        }
        failed(format!(
            "no zone on record as this project's serves, but whether another does can't be told: {}",
            wrong.join("; ")
        ))
    }

    /// Put a zone whose record is damaged aside for good, so that zones can be given out and names
    /// freed again. **Only once it serves nobody and has no hostname**: nothing here can tell
    /// whether it is ours to stop, and a name may be freed by this (P0-CDN-7).
    pub async fn set_aside(&self, zone_id: u64, now: u64) -> Result<(), String> {
        let zone = ZoneId::new(zone_id).ok_or("not a zone id")?;
        let _one_at_a_time = self.lock(zone_id).await;
        let bad = self.store.cdn_unreadable_zones();
        if !(bad.map_err(|e| e.to_string())?.iter()).any(|(z, _)| *z == zone_id) {
            return Err("there is no damaged record of that zone".into());
        }
        let read = self.look(zone, None).await.map_err(|e| e.to_string())?;
        if read.is_some_and(|z| !z.closed()) {
            return Err(
                "the zone may still serve: in the provider's dashboard, switch on its block rule, \
                 set its cap to 1 byte and take its hostname off (DNS first), then ask again"
                    .into(),
            );
        }
        let done = self.store.cdn_set_aside_damaged(zone_id, now);
        done.map_err(|e| e.to_string())
    }
}

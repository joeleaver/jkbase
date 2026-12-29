//! Keeping a zone in service within its project's budget, and what is said about it.
//!
//! What a project spent is what its zones delivered, by the provider's statistics, and what they
//! fetched from us, by ours. Reading those often and blocking the zone at the budget is the main
//! stop. The figures run behind the traffic (a minute, seen once), so two limits stand without
//! them: the zone's cap at the provider, and origin's refusal to feed a zone that is over.
//! **None is exact.** The cap was seen to cut off 17 minutes late (one measurement, not a bound),
//! so nothing here may tell anyone that a budget is a hard limit.

use super::setup::{UNSURE, as_wanted, only_ours};
use super::*;
use crate::store::{CdnStop, cdn_month};
use jkbase_cdn::Month;
use jkbase_common::cdn::{
    CdnBudgetSet, CdnMonth, CdnPace, CdnPool, CdnState, CdnSummary, CdnZoneInfo, LATE, PRICING,
};

/// How long into a month last month's figures are still read, for the bytes that come in late.
const LATE_FIGURES_SECS: u64 = 2 * 86400;
/// Usage unread for longer than this is an alarm.
const USAGE_STALE_SECS: u64 = 15 * 60;
/// A zone stopped at its cap comes back within 5 seconds of a raise (measured). One look waits
/// this long for it, so that a raise can say that it is in force,
const REVIVES_SECS: u32 = 15;
/// and it isn't called stopped by the provider for this long.
const SLOW_TO_REVIVE_SECS: u64 = 600;

/// All an owner is told of a failure: the operator has the rest.
const FAILING: &str = "something at the CDN failed; jkbase tries again every few minutes";

/// What a project may still spend, as a cap for its zone.
pub(super) struct Left {
    pub cap: Cap,
    pub over: bool,
    pub bytes: u64,
    pub spent: u64,
    /// What this zone delivered.
    here: u64,
    /// All of the month's use is known. If not, `spent` is the least it can be: enough to stop a
    /// zone on, not to raise its cap or open it.
    pub sure: bool,
}

impl Cdn {
    /// The provider holds its cap against what this zone delivered alone, so the cap is that and
    /// what is left; what was fetched from us, or delivered by an earlier zone, comes off it.
    pub(super) fn left(&self, zone: ZoneId, a: &CdnAssignment, now: u64) -> Step<Left> {
        let budget = self.store.cdn_budget(&a.owner)?.map_or(0, |b| b.bytes);
        let month = self.store.cdn_spent(&a.owner, now)?;
        let (spent, sure) = (month.used_bytes(), !month.incomplete);
        let here = match self.store.cdn_usage(zone.get(), &month.month) {
            Err(_) if !sure => 0,
            row => row?.delivered,
        };
        let elsewhere = spent.saturating_sub(here);
        let over = spent >= budget;
        Ok(Left {
            cap: match over && !sure {
                true => Cap::LOWEST,
                false => Cap::at_most(budget.saturating_sub(elsewhere)),
            },
            over,
            bytes: budget.saturating_sub(spent),
            spent,
            here,
            sure,
        })
    }

    /// One look at a zone that serves: read what it used, hold it to the budget, repair it.
    pub(super) async fn keep(&self, zone: ZoneId, a: &CdnAssignment, now: u64) -> Step {
        let (a, trouble) = match self.poll(zone, a, now).await {
            Ok(a) => (a, None),
            Err(e) => (a.clone(), Some(e)),
        };
        // Whether or not that worked: the cap must stand either way.
        let read = self.enforce(zone, &a, now).await?;
        match trouble {
            Some(e) => Err(e),
            None => self.repair(zone, &a, read).await,
        }
    }

    pub(super) async fn poll(
        &self,
        zone: ZoneId,
        a: &CdnAssignment,
        now: u64,
    ) -> Step<CdnAssignment> {
        let polled = self.poll_figures(zone, now).await;
        match polled {
            Ok(()) => {
                let here = self.store.cdn_usage(zone.get(), &cdn_month(now).name)?;
                let spent = self.store.cdn_spent(&a.owner, now)?.used_bytes();
                self.change(zone, &a.owner, |a| {
                    a.usage_read_unix = Some(now);
                    pace::note(&mut a.figures, here.delivered, spent, now);
                })
            }
            Err(e) => {
                let since = a.usage_read_unix.unwrap_or(a.taken_unix);
                if now.saturating_sub(since) > USAGE_STALE_SECS {
                    tracing::error!(%zone, since, "cdn: ALARM: usage can't be read; only the \
                        provider's cap holds the zone now");
                }
                failed(format!("usage can't be read, the zone's cap holds: {e}"))
            }
        }
    }

    pub(super) async fn poll_figures(&self, zone: ZoneId, now: u64) -> Step {
        let month = cdn_month(now);
        if now - month.start_unix < LATE_FIGURES_SECS {
            let last = cdn_month(month.start_unix - 1);
            // For the bill alone, and asked again at the next look: the budget is this month's.
            if let Err(e) = self.poll_month(zone, &last).await {
                tracing::error!(%zone, month = last.name, "cdn: last month's usage can't be read: {e}");
            }
        }
        self.poll_month(zone, &month).await
    }

    async fn poll_month(&self, zone: ZoneId, month: &Month) -> Step {
        let usage = self.provider.usage(zone, month).await?;
        self.store.cdn_note_usage(zone.get(), &month.name, &usage)?;
        Ok(())
    }

    /// Make the zone refuse everything, by the block and by its cap, `cap` or the lowest there is
    /// if the block fails. Each is a stop of its own at the provider, so one that fails must not
    /// keep the other from being tried. Read back; an error says what holds.
    pub(super) async fn stop(&self, zone: ZoneId, cap: Cap) -> Step {
        let was = self.provider.read(zone, None).await;
        if was.as_ref().is_ok_and(|z| z.cap == 0) {
            tracing::error!(%zone, "cdn: a zone had no limit at all; setting it again");
        }
        let mut wrong = Vec::new();
        let is_blocked = was.as_ref().is_ok_and(|z| z.blocked);
        if !is_blocked && let Err(e) = self.provider.set_blocked(zone, true).await {
            wrong.push(e.to_string());
        }
        let cap = if wrong.is_empty() { cap } else { Cap::LOWEST };
        let is_capped = was.as_ref().is_ok_and(|z| z.cap == cap.get());
        if !is_capped && let Err(e) = self.provider.set_cap(zone, cap).await {
            wrong.push(e.to_string());
        }
        let holds = match self.provider.read(zone, None).await {
            Ok(z) if z.blocked && z.cap == cap.get() => return Ok(()),
            Ok(z) if z.blocked => {
                "the zone refuses every request, but its monthly cap isn't what it should be".into()
            }
            // A cap of a byte stops one at once (measured), if anything was sent.
            Ok(z) if z.cap == Cap::LOWEST.get() => "the zone isn't blocked; its monthly cap is at \
                the lowest there is, which stops it soon"
                .into(),
            Ok(z) if !z.live => {
                "the zone isn't blocked and its cap isn't lowered, but the provider has stopped it"
                    .into()
            }
            Ok(z) => format!(
                "ALARM: THE ZONE STILL SERVES, neither blocked nor at its new cap; the provider's \
                 cap of {} bytes this month is all that holds it",
                z.cap
            ),
            Err(e) => {
                wrong.push(e.to_string());
                "whether the zone is stopped isn't known".into()
            }
        };
        failed(format!("{holds} ({})", wrong.join("; ")))
    }

    /// Make the zone's cap and block what the budget says now, from the figures we have.
    /// Returns the zone as read after that, compared with what is wanted.
    async fn enforce(&self, zone: ZoneId, a: &CdnAssignment, now: u64) -> Step<Zone> {
        let left = self.left(zone, a, now)?;
        let ends = match pace::pace(&a.figures, left.bytes, now, cdn_month(now).end_unix) {
            CdnPace::Measured { ends_unix, .. } => ends_unix,
            CdnPace::NoFreshFigures { .. } => None,
        };
        let read_unix = a.usage_read_unix;
        let project_id = &a.owner.project_id;
        match (self.store).cdn_note_spend(&a.owner, left.spent, ends, read_unix, now) {
            Ok(None) => {}
            Ok(Some(n)) => tracing::warn!(%project_id, percent = n.percent, "cdn: {}", n.text()),
            // No reason not to hold the zone to it.
            Err(e) => {
                tracing::error!(%project_id, "cdn: can't note what the owner is to hear: {e:#}")
            }
        }
        if left.over {
            if !a.over_budget {
                // Before the block, or a crash between them would leave it on for good.
                self.change(zone, &a.owner, |a| a.over_budget = true)?;
            }
            self.stop(zone, left.cap).await?;
            let blocked = self.wanted(zone, a, true)?;
            return Ok(self.provider.read(zone, Some(&blocked)).await?);
        }
        let wanted = self.wanted(zone, a, a.over_budget)?;
        let mut read = self.provider.read(zone, Some(&wanted)).await?;
        if !left.sure && (a.over_budget || (read.cap != 0 && left.cap.get() > read.cap)) {
            return failed(UNSURE);
        }
        if a.over_budget || !read.live {
            // Before the cap: raising it alone may bring the zone back, with its cache.
            self.settle_purges(zone).await?;
        }
        let was = read.cap;
        let mut raised = a.raised_unix;
        if left.cap.get() > was {
            // Before it is: the answer may be lost.
            raised = Some(now);
            self.change(zone, &a.owner, |a| a.raised_unix = raised)?;
        }
        if left.cap.get() != was {
            read = self.confirm_cap(zone, &wanted, left.cap).await?;
        }
        let reviving = raised.is_some_and(|at| now.saturating_sub(at) < SLOW_TO_REVIVE_SECS);
        for _ in 0..REVIVES_SECS {
            if read.live || !reviving {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            read = self.provider.read(zone, Some(&wanted)).await?;
        }
        if a.over_budget {
            read = self.open(zone, a, left.cap).await?;
            self.change(zone, &a.owner, |a| a.over_budget = false)?;
        }
        if !read.live && reviving {
            return Err(CdnTrouble::Waiting(
                "the monthly limit at the CDN was raised, and the CDN is still bringing the files \
                 address back"
                    .into(),
            ));
        }
        let stopped = match read.live {
            true => None,
            // The provider's own counter was seen at 0 until it cut off. That is why it decides
            // nothing about spending; at a cut-off it is the only sign of which stop it was.
            false if read.used_this_month.max(left.here) >= read.cap => Some(CdnStop::Cap),
            false => Some(CdnStop::Account),
        };
        // Back by itself, at a time nobody chose: whatever it kept may be out of date.
        if read.live && a.stopped == Some(CdnStop::Account) {
            self.provider.purge_zone(zone).await?;
        }
        if stopped != a.stopped || (read.live && raised.is_some()) {
            self.change(zone, &a.owner, |a| {
                a.stopped = stopped;
                a.raised_unix = a.raised_unix.filter(|_| !read.live);
            })?;
        }
        match stopped {
            None => Ok(read),
            Some(CdnStop::Cap) => failed(
                "the provider stopped the zone at its monthly cap, though by our figures the \
                 budget has room: they may be behind, or its counter still last month's",
            ),
            Some(CdnStop::Account) => {
                tracing::error!(%zone, "cdn: ALARM: the provider stopped a zone that is below its cap");
                failed(
                    "the provider stopped the zone, and not for its cap: look at the account's \
                     balance",
                )
            }
        }
    }

    /// A zone that stood still for its budget keeps its cache, so nobody waits for it to fill
    /// again; but nothing that was to be purged meanwhile may come back with it.
    async fn settle_purges(&self, zone: ZoneId) -> Step {
        if let Some(n) = self.store.cdn_purges_upto(zone.get())? {
            self.provider.purge_zone(zone).await?;
            self.store.cdn_purges_done_upto(zone.get(), n)?;
        }
        Ok(())
    }

    /// Put right what differs from what we set, and renew the certificate.
    async fn repair(&self, zone: ZoneId, was: &CdnAssignment, mut read: Zone) -> Step {
        // Enforcing may have blocked or opened it.
        let Some((_, a)) = self.store.cdn_zone_of(&was.owner.project_id)? else {
            return Ok(());
        };
        let wanted = self.wanted(zone, &a, a.over_budget)?;
        if !read.differences.is_empty() {
            tracing::error!(%zone, differences = ?read.differences, "cdn: a zone isn't as we set it; setting it again");
            self.provider.configure(zone, &wanted).await?;
            read = self.provider.read(zone, Some(&wanted)).await?;
            as_wanted(&read)?;
        }
        only_ours(&read, a.hostname.as_deref())?;
        // On its way out: the name is taken off soon.
        if matches!(a.phase, CdnPhase::Leaving { .. }) {
            return Ok(());
        }
        let (host, cert) = self.files_host(&a).await?;
        self.attach(zone, &a, &read, &host, &cert).await
    }

    /// Set a project's budget, and its zone's cap with it before this returns. A zone that serves
    /// goes on serving: only its cap changes. `None`: no such project.
    pub async fn set_budget(
        &self,
        project_id: &str,
        bytes: u64,
        now: u64,
    ) -> Step<Option<CdnBudgetSet>> {
        let Some((owner, used_bytes)) = set_budget(&self.store, project_id, bytes, now)? else {
            return Ok(None);
        };
        let mut problem = self.enforce_budget(project_id, &owner, now).await?;
        // A stop: whatever of theirs may serve.
        if problem.is_none() && bytes <= used_bytes {
            problem = self.none_astray(now).await.err();
        }
        let mut out = CdnBudgetSet {
            budget_bytes: bytes,
            used_bytes,
            in_force: true,
            problem: None,
        };
        if let Some(p) = problem {
            tracing::error!(project_id, "cdn: the new budget isn't in force yet: {p}");
            (out.in_force, out.problem) = (false, Some(p.to_string()));
        }
        Ok(Some(out))
    }

    /// Make the project's zone what its budget says, now. Returns what is wrong; nothing is only
    /// after the zone was read (P0-CDN-10), or without one.
    async fn enforce_budget(
        &self,
        project_id: &str,
        owner: &CdnOwner,
        now: u64,
    ) -> Step<Option<CdnTrouble>> {
        while let Some((zone_id, _)) = self.store.cdn_zone_of(project_id)? {
            let _one_at_a_time = self.lock(zone_id).await;
            // As it is now that it's our turn.
            let its = |r: Option<(u64, CdnAssignment)>| r.filter(|(z, _)| *z == zone_id);
            let Some((_, a)) = its(self.store.cdn_zone_of(project_id)?) else {
                continue;
            };
            let problem = match (ZoneId::new(zone_id), a.phase) {
                (Some(zone), CdnPhase::Ready | CdnPhase::Serving | CdnPhase::Leaving { .. })
                    if a.checked && a.owner == *owner =>
                {
                    // Without polling: a raise doesn't wait for the statistics.
                    self.enforce(zone, &a, now).await.err()
                }
                // Not open to anyone by its record. Waiting for something else than the provider
                // is no problem of the budget's.
                _ => match self.steps(zone_id, now).await {
                    Err(e @ CdnTrouble::Failed(_)) => Some(e),
                    Ok(()) | Err(CdnTrouble::Waiting(_) | CdnTrouble::Until(..)) => None,
                },
            };
            // Else it was parked, and that trouble isn't this project's: on with what it has now.
            if its(self.store.cdn_zone_of(project_id)?).is_some() {
                return Ok(problem);
            }
        }
        Ok(None)
    }
}

/// Record a budget. With what was spent of it this month.
pub fn set_budget(
    store: &Store,
    project_id: &str,
    bytes: u64,
    now: u64,
) -> anyhow::Result<Option<(CdnOwner, u64)>> {
    let Some(owner) = owner(store, project_id)? else {
        return Ok(None);
    };
    let spent = store.cdn_spent(&owner, now)?.used_bytes();
    let owner = store.cdn_set_budget(project_id, bytes, spent, now)?;
    Ok(owner.map(|o| (o, spent)))
}

fn owner(store: &Store, project_id: &str) -> anyhow::Result<Option<CdnOwner>> {
    let project = store.get_project(project_id)?;
    Ok(project
        .and_then(|p| p.generation)
        .map(|generation| CdnOwner {
            project_id: project_id.into(),
            generation,
        }))
}

/// What the owner is shown. `None`: no such project.
pub fn summary(
    store: &Store,
    offered: bool,
    project_id: &str,
    now: u64,
) -> anyhow::Result<Option<CdnSummary>> {
    let Some(owner) = owner(store, project_id)? else {
        return Ok(None);
    };
    let zone = store.cdn_zone_of(project_id)?.map(|(_, a)| a);
    let budget = store.cdn_budget(&owner)?;
    let month = cdn_month(now).name;
    let (this, earlier): (Vec<_>, Vec<_>) =
        (store.cdn_months(&owner)?.into_iter()).partition(|m| m.month == month);
    let state = match &zone {
        None => CdnState::Off,
        Some(a) => match a.phase {
            CdnPhase::Off => CdnState::Off,
            CdnPhase::Leaving { .. } => CdnState::SwitchingOff,
            CdnPhase::Taken | CdnPhase::SettingUp | CdnPhase::Ready => CdnState::SettingUp,
            CdnPhase::Serving if a.over_budget || a.stopped == Some(CdnStop::Cap) => {
                CdnState::OverBudget
            }
            CdnPhase::Serving if a.stopped.is_some() => CdnState::Stopped,
            CdnPhase::Serving => CdnState::On,
        },
    };
    let bytes = budget.as_ref().map_or(0, |b| b.bytes);
    let this_month = this.into_iter().next().unwrap_or(CdnMonth {
        month,
        ..Default::default()
    });
    let left = bytes.saturating_sub(this_month.used_bytes());
    let pace = (zone.as_ref())
        .filter(|_| state == CdnState::On)
        .map(|a| pace::pace(&a.figures, left, now, cdn_month(now).end_unix));
    let mut notices = budget.as_ref().map_or(vec![], |b| b.notices.clone());
    notices.reverse();
    Ok(Some(CdnSummary {
        project_id: project_id.into(),
        offered,
        state,
        waiting_for: zone.as_ref().and_then(|a| {
            let failing = a.failing.as_ref().map(|_| FAILING.to_string());
            a.waiting_for.clone().or(failing)
        }),
        hostname: zone.as_ref().and_then(|a| a.hostname.clone()),
        budget_bytes: bytes,
        this_month,
        usage_read_unix: zone.and_then(|a| a.usage_read_unix),
        pace,
        late: LATE.into(),
        earlier,
        notices,
        pricing: PRICING,
    }))
}

/// The pool, for the operator.
pub fn pool(store: &Store, offered: bool) -> anyhow::Result<CdnPool> {
    let mut zones: Vec<CdnZoneInfo> = (store.cdn_zones()?.into_iter())
        .map(|r| {
            let (state, owner, note) = match r.state {
                CdnZoneState::Free => ("free", None, None),
                CdnZoneState::Assigned(a) => {
                    ("assigned", Some(a.owner), a.failing.or(a.waiting_for))
                }
                CdnZoneState::Retiring(t) => ("retiring", Some(t.owner), None),
                CdnZoneState::Parked { owner, note, .. } => ("parked", owner, note),
            };
            CdnZoneInfo {
                zone_id: r.zone_id,
                state: state.into(),
                project_id: owner.map(|o| o.project_id),
                note,
            }
        })
        .collect();
    let bad = store.cdn_unreadable_zones()?.into_iter();
    zones.extend(bad.map(|(zone_id, project_id)| CdnZoneInfo {
        zone_id,
        state: "damaged".into(),
        project_id,
        note: Some("its row can't be read, so nobody watches it".into()),
    }));
    Ok(CdnPool {
        offered,
        free: zones.iter().filter(|z| z.state == "free").count(),
        zones,
    })
}

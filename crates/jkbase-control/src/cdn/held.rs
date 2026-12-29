//! The hold after a restore ([`CdnHold`]): the records are an older copy's, so nothing is opened,
//! given out, raised or let go on the strength of them, until the platform admin has gone through
//! them ([`Cdn::resume`]).
//!
//! **What is provably right goes on serving** (P0-CDN-11): a zone that is open, holds the token key
//! made for this one assignment, has the project's files address as its only hostname and every
//! setting as we set it, and that the copy has as switched on. The server that ran before the
//! restore had it open, which is newer than the copy. It is purged first: what was deleted since
//! the copy isn't known. A zone found blocked stays blocked, as why isn't known either.
//!
//! Everything else that is surely ours is stopped, and visitors are led back to jkbase; so is a zone
//! of which any of this **can't be told or done** ([`Cdn::fit`]): it would serve what was deleted, or
//! unmetered. What isn't surely ours is left alone, reported, and in the way of the resume.
//!
//! **What bounds the spending.** A zone's cap is always set to the budget less what the month took
//! elsewhere (fetched from us, or delivered by an earlier zone), and the copy knows of no more
//! elsewhere than there was. So the cap as found, and what is elsewhere by the copy, are together
//! never more than the real budget, raised or lowered since: that is the budget while held
//! ([`CdnHeld::budget`]). It is worked out once, as what is fetched from then on lowers the cap. The
//! cap itself is never raised. No cap proves nothing: then the copy's budget counts.

use super::*;
use crate::store::{CdnHeld, CdnHold};
use futures_util::future::join_all;

/// For owners and the platform admin alike.
pub(super) const HELD: &str = "the CDN is held after a restore of jkbase's records, until the \
                               platform operator has checked them";
const UNWRITTEN: &str = "jkbase can't write its mark beside the control store, and gives out \
                         nothing new on the CDN until it can";
/// All looks for a resume together, which somebody waits for.
const RESUME_WITHIN: Duration = Duration::from_secs(120);
/// Zones read at once for it.
const READ_AT_ONCE: usize = 8;

/// Why nothing may be given out or let go, if so.
pub(super) fn why_held(hold: &CdnHold) -> Option<&'static str> {
    match hold {
        CdnHold::No => None,
        CdnHold::Unwritten(_) => Some(UNWRITTEN),
        CdnHold::Restored { .. } => Some(HELD),
    }
}

/// The zone is somebody's, and not surely ours: it hasn't the key we gave it.
pub(super) fn in_doubt(read: &Zone) -> bool {
    !read.has_key && (!read.serves_nobody() || !read.hostnames.is_empty())
}

impl Cdn {
    pub(super) fn left_alone<T>(&self, zone: ZoneId) -> Step<T> {
        self.store.cdn_alarm(CdnAlarm::NotSurelyOurs);
        failed(format!(
            "ALARM: zone {zone} isn't blocked or has a hostname, and hasn't the key we gave it. It \
             may not be ours, so it was left alone, and nobody meters it: look at it"
        ))
    }

    /// Before anything is opened, raised or let go.
    pub(super) fn may_give(&self) -> Step {
        match why_held(&self.store.cdn_hold()?) {
            None => Ok(()),
            Some(why) => Err(CdnTrouble::Waiting(why.into())),
        }
    }

    /// The line of the hold after a restore, if there is one.
    pub(super) fn held_line(&self) -> anyhow::Result<Option<u64>> {
        Ok(match self.store.cdn_hold()? {
            CdnHold::Restored { line, .. } => Some(line),
            _ => None,
        })
    }

    /// What `a`'s project may spend in a month: the budget on record, but while held no more than
    /// its zone shows.
    pub(super) fn budget(&self, a: &CdnAssignment) -> anyhow::Result<u64> {
        let row = self.store.cdn_budget(&a.owner)?;
        // Set since the restore, so it is the admin's word.
        let set = row.as_ref().filter(|b| !b.outdated).map(|b| b.bytes);
        let bytes = row.map_or(0, |b| b.bytes);
        let line = self.held_line()?;
        let shown = a.held.filter(|h| Some(h.line) == line);
        Ok(match shown.and_then(|h| h.budget) {
            Some(shown) => set.map_or(shown, |set| set.min(shown)),
            None => bytes,
        })
    }

    /// Whether origin feeds the zone and its purges go out: while held, only once it was found to
    /// be right by this process.
    pub(super) fn is_kept(&self, zone_id: u64, a: &CdnAssignment) -> bool {
        match self.held_line() {
            Ok(None) => true,
            Ok(Some(line)) => {
                let away = a.held.is_some_and(|h| h.line == line && h.away);
                !away && lock(&self.kept).contains(&zone_id)
            }
            Err(_) => false,
        }
    }

    /// One look at a zone of a project, while held. `a` is `checked`.
    pub(super) async fn hold(&self, zone: ZoneId, a: &CdnAssignment, line: u64, now: u64) -> Step {
        let wanted = self.wanted(zone, a, false)?;
        let read = match self.look(zone, Some(&wanted)).await {
            Ok(read) => read,
            Err(e) => {
                // It was right before, so it is metered and stopped as ever.
                if self.is_kept(zone.get(), a) {
                    self.keep(zone, a, now).await?;
                }
                return Err(e);
            }
        };
        let held = a.held.filter(|h| h.line == line);
        if let Some(read) = &read
            && a.phase != CdnPhase::Off
            && !held.is_some_and(|h| h.away)
        {
            match self.fit(zone, a, read, line, now).await {
                Ok(Some(a)) => return self.go_on(zone, &a, now).await,
                Ok(None) => {}
                Err(e) => tracing::error!(%zone, "cdn: a zone can't be kept while held: {e}"),
            }
        }
        lock(&self.kept).remove(&zone.get());
        match read {
            Some(read) if in_doubt(&read) => self.left_alone(zone),
            read => self.keep_shut(zone, a, read, line, now).await,
        }
    }

    /// Open, surely ours, and as we set it up for this project.
    async fn is_right(&self, a: &CdnAssignment, read: &Zone) -> Step<bool> {
        if !read.has_key || read.blocked || !read.differences.is_empty() {
            return Ok(false);
        }
        let [only] = &read.hostnames[..] else {
            return Ok(false);
        };
        let host = match &a.hostname {
            Some(h) => h.clone(),
            None => match self.files.hostname(&a.owner.project_id).await {
                Ok(host) => host,
                Err(e) => {
                    return failed(format!(
                        "whether its hostname is the project's can't be told: {e}"
                    ));
                }
            },
        };
        Ok(only.name.eq_ignore_ascii_case(&host))
    }

    /// Everything that a zone needs to stay in service: it is right, there is a budget to hold it to,
    /// and what was deleted is out of it. `None`: it isn't right. **After an error too it is
    /// stopped**, so whatever may fail before it is metered belongs in here.
    async fn fit(
        &self,
        zone: ZoneId,
        a: &CdnAssignment,
        read: &Zone,
        line: u64,
        now: u64,
    ) -> Step<Option<CdnAssignment>> {
        if !self.is_right(a, read).await? {
            return Ok(None);
        }
        let left = self.left(zone, a, now)?;
        let budget = match a.held.filter(|h| h.line == line).and_then(|h| h.budget) {
            // Lower for good if it was set lower: the cap goes down with it, and not up again.
            Some(_) => left.budget,
            // One set since the restore already lowers the cap, and it isn't raised again.
            None => {
                let shown = self.shown_budget(zone, a, read, left.elsewhere)?;
                let set = self.store.cdn_budget(&a.owner)?.filter(|b| !b.outdated);
                set.map_or(shown, |b| b.bytes.min(shown))
            }
        };
        let a = self.change(zone, &a.owner, |a| {
            a.hostname = read.hostnames.first().map(|h| h.name.clone());
            if matches!(a.phase, CdnPhase::Taken | CdnPhase::SettingUp) {
                a.phase = CdnPhase::Ready;
            }
            a.over_budget = false;
            a.held = Some(CdnHeld {
                line,
                budget: Some(budget),
                // Switched off just now, perhaps.
                away: a.held.is_some_and(|h| h.line == line && h.away),
            });
        })?;
        // Before origin feeds it again. Later ones go out, and are repeated, as ever.
        if !lock(&self.kept).contains(&zone.get()) {
            self.settle_purges(zone).await?;
            lock(&self.kept).insert(zone.get());
        }
        Ok(Some(a))
    }

    /// A zone that is [`Self::fit`].
    async fn go_on(&self, zone: ZoneId, a: &CdnAssignment, now: u64) -> Step {
        match a.phase {
            CdnPhase::Leaving { dns_clear_unix } => {
                self.leave(zone, a, dns_clear_unix, now).await?
            }
            _ => self.keep(zone, a, now).await?,
        }
        match a.phase {
            // DNS may not lead there yet, and isn't led there now.
            CdnPhase::Ready => self.may_give(),
            _ => Ok(()),
        }
    }

    /// See the module's comment.
    fn shown_budget(
        &self,
        zone: ZoneId,
        a: &CdnAssignment,
        read: &Zone,
        elsewhere: u64,
    ) -> Step<u64> {
        let on_record = self.store.cdn_budget(&a.owner)?.map_or(0, |b| b.bytes);
        if read.cap == 0 {
            self.store.cdn_alarm(CdnAlarm::CapAboveBudget);
            tracing::error!(%zone, "cdn: ALARM: a zone had no limit at all when the records were \
                restored; it gets that of the restored budget");
            return Ok(on_record);
        }
        let shown = elsewhere.saturating_add(read.cap);
        if shown > on_record {
            self.store.cdn_alarm(CdnAlarm::CapAboveBudget);
            tracing::error!(%zone, project_id = %a.owner.project_id, on_record, shown,
                "cdn: ALARM: a zone's cap is above the restored budget, so that was raised since, or \
                 somebody set the cap by hand; the zone goes on up to its cap");
        }
        Ok(shown)
    }

    /// A zone that isn't kept in service: see that it is shut. `read` is None if the provider has
    /// it no more; it is surely ours, or nobody's.
    async fn keep_shut(
        &self,
        zone: ZoneId,
        a: &CdnAssignment,
        read: Option<Zone>,
        line: u64,
        now: u64,
    ) -> Step {
        let open = read.as_ref().is_some_and(|z| !z.serves_nobody());
        let ours = read.as_ref().is_some_and(|z| z.has_key);
        let mut host = a.hostname.clone();
        if let (None, Some(read)) = (&host, &read)
            && !read.hostnames.is_empty()
            && let Ok(name) = self.files.hostname(&a.owner.project_id).await
        {
            host = read.host(&name).map(|_| name);
        }
        // On record before it is stopped, or a crash between would leave DNS pointing there.
        let noted = self.change(zone, &a.owner, |a| {
            a.hostname = host;
            if open {
                a.held = Some(CdnHeld {
                    line,
                    budget: a.held.filter(|h| h.line == line).and_then(|h| h.budget),
                    away: true,
                });
            }
            // Set up anew after the resume.
            if !matches!(a.phase, CdnPhase::Leaving { .. } | CdnPhase::Off) {
                a.phase = CdnPhase::SettingUp;
            }
        });
        // Also if that couldn't be recorded: a zone that serves unwatched is worse.
        if open {
            tracing::error!(%zone, "cdn: a zone was open that can't be kept while the CDN is held; stopping it");
            let cap = read.as_ref().map_or(0, |z| z.cap);
            self.stop(zone, Cap::at_most(cap)).await?;
        }
        let a = &noted?;
        if ours {
            self.count(zone, now).await;
        }
        self.lead_back(zone, a, line).await;
        match a.phase == CdnPhase::Off && read.is_none_or(|z| z.closed()) {
            true => Ok(()),
            false => self.may_give(),
        }
    }

    /// Visitors of a zone we stopped are served from jkbase meanwhile. The hostname stays on the
    /// zone until the resume, whose own wait for DNS begins anew (P0-CDN-7).
    async fn lead_back(&self, zone: ZoneId, a: &CdnAssignment, line: u64) {
        let away = a.held.is_some_and(|h| h.line == line && h.away);
        let leaving = matches!(a.phase, CdnPhase::Leaving { .. });
        let Some(host) = a.hostname.as_ref().filter(|_| away || leaving) else {
            return;
        };
        match self.files.point_away(host).await {
            Ok(true) => {}
            Ok(false) => tracing::info!(%zone, "cdn: DNS still leads to a zone that is stopped"),
            Err(e) => tracing::error!(%zone, "cdn: DNS can't be led away from a stopped zone: {e}"),
        }
    }

    /// The records have been gone through: act on them again. Refused, with why, until every zone
    /// was read just now and none is in doubt, and every budget with a zone was set again, as it
    /// may have been lowered since the copy.
    pub async fn resume(&self, now: u64) -> Result<(), String> {
        match self.store.cdn_hold().map_err(|e| e.to_string())? {
            CdnHold::No => return Ok(()),
            CdnHold::Unwritten(why) => return Err(format!("{UNWRITTEN}: {why}")),
            CdnHold::Restored { .. } => {}
        }
        let wrong = tokio::time::timeout(RESUME_WITHIN, self.in_the_way(now)).await;
        let wrong = wrong
            .map_err(|_| "looking at every zone took too long: try again".to_string())?
            .map_err(|e| format!("{e:#}"))?;
        if !wrong.is_empty() {
            return Err(format!("the CDN stays held: {}", wrong.join("; ")));
        }
        self.store.cdn_end_hold().map_err(|e| format!("{e:#}"))?;
        // Each is to be looked at once more now, and what waited goes out.
        self.watch.forget();
        self.store.cdn_purges_asked().notify_one();
        tracing::warn!("cdn: resumed by the platform admin");
        Ok(())
    }

    async fn in_the_way(&self, now: u64) -> anyhow::Result<Vec<String>> {
        let (rows, bad) = self.store.cdn_zones_and_damaged()?;
        let mut wrong: Vec<String> = (bad.iter())
            .map(|(z, _)| format!("the record of zone {z} can't be read"))
            .collect();
        for row in &rows {
            if let CdnZoneState::Assigned(a) = &row.state {
                // One that can't be read has to be set again too.
                let set = self.store.cdn_budget(&a.owner).ok().flatten();
                if set.is_none_or(|b| b.outdated) {
                    wrong.push(format!(
                        "the budget of {} is from before the restore: set it again, also if it is \
                         the same",
                        a.owner.project_id
                    ));
                }
            }
        }
        for some in rows.chunks(READ_AT_ONCE) {
            let looks = join_all(some.iter().map(|r| self.advance(r.zone_id, now))).await;
            for (row, look) in some.iter().zip(looks) {
                if let Err(CdnTrouble::Failed(why)) = look {
                    wrong.push(format!("zone {}: {why}", row.zone_id));
                }
            }
        }
        Ok(wrong)
    }
}

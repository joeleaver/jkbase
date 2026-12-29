//! Taking a zone out of service: when the owner switches the CDN off, and when the project is
//! deleted. DNS goes first (P0-CDN-7), the hostname after it, and at the end the zone is blocked,
//! empty and at the lowest cap there is.

use super::setup::{as_wanted, only_ours};
use super::*;
use crate::store::{CdnRetirement, random_hex};
use jkbase_cdn::CdnError;

/// From when DNS no longer names the zone until its hostname comes off: twice the TTL the record
/// may have ([`FilesAddress::point_at_zone`]).
pub const DNS_WAIT_SECS: u64 = 600;

impl Cdn {
    /// Switching off. The zone goes on serving, within the budget, until nobody is sent there.
    pub(super) async fn leave(
        &self,
        zone: ZoneId,
        a: &CdnAssignment,
        clear: Option<u64>,
        now: u64,
    ) -> Step {
        if let Some(host) = &a.hostname {
            if let Err(e) = self.keep(zone, a, now).await {
                tracing::error!(%zone, "cdn: while switching off: {e}");
            }
            let clear = self.dns_away(host, clear, now).await?;
            self.change(zone, &a.owner, |a| {
                if let CdnPhase::Leaving { dns_clear_unix } = &mut a.phase {
                    *dns_clear_unix = clear;
                }
            })?;
            waited(clear, now)?;
        }
        // From here on it isn't ready any more, should it be switched on again half-way.
        let a = &self.change(zone, &a.owner, |a| a.certificate = None)?;
        if !matches!(a.phase, CdnPhase::Leaving { .. }) {
            return Ok(());
        }
        let wanted = self.wanted(zone, a, true)?;
        match self.close(zone, a.hostname.as_deref(), &wanted).await? {
            Closed::Empty => {}
            Closed::Gone => {
                let note = "the provider has no such zone any more";
                self.store.cdn_park(zone.get(), Some(note), now)?;
                return Ok(());
            }
        }
        self.change(zone, &a.owner, |a| {
            a.hostname = None;
            (a.over_budget, a.stopped) = (false, None);
            // Unless it was switched on again meanwhile, which sets it up anew.
            if matches!(a.phase, CdnPhase::Leaving { .. }) {
                a.phase = CdnPhase::Off;
            }
        })?;
        Ok(())
    }

    /// The project is gone. Origin feeds the zone no more since that moment
    /// ([`Cdn::origin_zone`]); the zone refuses what it has cached from the first step on.
    pub(super) async fn retire(&self, zone: ZoneId, t: &CdnRetirement, now: u64) -> Step {
        if !t.touched {
            let note = "taken for a project that was deleted before the zone was used";
            self.store.cdn_park(zone.get(), Some(note), now)?;
            return Ok(());
        }
        match self.provider.read(zone, None).await {
            Ok(z) if z.blocked => {}
            Ok(_) => self.provider.set_blocked(zone, true).await?,
            // Its name may still be in DNS, so what follows is the same.
            Err(CdnError::NotFound { .. }) => {}
            Err(e) => return Err(e.into()),
        }
        // Its last bytes, for the bill. They are no reason to keep it.
        if let Err(e) = self.poll_figures(zone, now).await {
            tracing::warn!(%zone, "cdn: a retiring zone's usage can't be read: {e}");
        }
        if let Some(host) = &t.hostname {
            let clear = self.dns_away(host, t.dns_clear_unix, now).await?;
            if clear != t.dns_clear_unix {
                self.store.cdn_retiring_dns_clear(zone.get(), clear)?;
            }
            waited(clear, now)?;
        }
        // Secrets nobody has: the ones it had were this project's.
        let wanted = Wanted {
            origin_host: self.origin_host.clone(),
            origin_secret: Secret::new(random_hex()),
            token_key: TokenKey::new(&random_hex())
                .ok_or(CdnTrouble::Failed("no random token key".into()))?,
            signed_only: true,
            blocked: true,
        };
        let note = match self.close(zone, t.hostname.as_deref(), &wanted).await? {
            Closed::Empty => None,
            Closed::Gone => Some("the provider has no such zone any more"),
        };
        self.store.cdn_park(zone.get(), note, now)?;
        tracing::info!(%zone, project_id = %t.owner.project_id, "cdn: zone parked; it can be deleted at the provider");
        Ok(())
    }

    /// Since when nobody can be told of the zone by asking for `host`. Asked again each time: a
    /// record that came back starts the wait anew.
    async fn dns_away(&self, host: &str, clear: Option<u64>, now: u64) -> Step<Option<u64>> {
        let away = self.files.point_away(host).await;
        Ok(match away.map_err(CdnTrouble::Failed)? {
            true => Some(clear.unwrap_or(now)),
            false => None,
        })
    }

    async fn close(&self, zone: ZoneId, host: Option<&str>, wanted: &Wanted) -> Step<Closed> {
        let read = match self.provider.read(zone, None).await {
            Ok(z) => z,
            Err(CdnError::NotFound { .. }) => return Ok(Closed::Gone),
            Err(e) => return Err(e.into()),
        };
        only_ours(&read, host)?;
        if !read.blocked {
            self.provider.set_blocked(zone, true).await?;
        }
        if let Some(h) = read.hostnames.first() {
            self.provider.remove_hostname(zone, &h.name).await?;
        }
        self.provider.configure(zone, wanted).await?;
        self.provider.purge_zone(zone).await?;
        let read = self.confirm_cap(zone, wanted, Cap::LOWEST).await?;
        only_ours(&read, None)?;
        as_wanted(&read)?;
        Ok(Closed::Empty)
    }
}

enum Closed {
    Empty,
    Gone,
}

fn waited(clear: Option<u64>, now: u64) -> Step {
    match clear {
        Some(at) if now >= at.saturating_add(DNS_WAIT_SECS) => Ok(()),
        Some(_) => Err(CdnTrouble::Waiting(
            "DNS leads away from the CDN; waiting for the old answers to run out".into(),
        )),
        None => Err(CdnTrouble::Waiting(
            "DNS still sends visitors to the CDN".into(),
        )),
    }
}

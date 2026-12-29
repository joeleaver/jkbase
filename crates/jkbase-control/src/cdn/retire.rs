//! Taking a zone out of service: when the owner switches the CDN off, and when the project is
//! deleted. DNS goes first (P0-CDN-7), the hostname after it, and at the end the zone is blocked,
//! empty and at the lowest cap there is.

use super::setup::{as_wanted, only_ours};
use super::*;
use crate::store::{CdnRetirement, random_hex};

impl Cdn {
    /// Switching off. The zone goes on serving, within the budget, until nobody is sent there.
    pub(super) async fn leave(
        &self,
        zone: ZoneId,
        a: &CdnAssignment,
        clear: Option<u64>,
        now: u64,
    ) -> Step {
        let a = match a.hostname {
            Some(_) => a,
            None => &self.shut_and_named(zone, a, now).await?,
        };
        if let Some(host) = &a.hostname {
            // One that was never opened stays shut; looking after it would open it.
            let shut = !a.over_budget
                && (self.provider.read(zone, None).await).is_ok_and(|read| read.blocked);
            let kept = match shut {
                true => self.poll(zone, a, now).await.map(drop),
                false => self.keep(zone, a, now).await,
            };
            if let Err(e) = kept {
                tracing::error!(%zone, "cdn: while switching off: {e}");
            }
            let note = |clear| {
                let noted = self.change(zone, &a.owner, |a| {
                    if let CdnPhase::Leaving { dns_clear_unix } = &mut a.phase {
                        *dns_clear_unix = clear;
                    }
                });
                noted.map(drop)
            };
            self.dns_away(zone, host, clear, now, note).await?;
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

    /// A zone that by its record was never given its hostname: shut, and with the name on record
    /// if it has it after all, so that DNS is led away before it comes off (P0-CDN-7).
    async fn shut_and_named(
        &self,
        zone: ZoneId,
        a: &CdnAssignment,
        now: u64,
    ) -> Step<CdnAssignment> {
        let read = self.shut(zone, a, now).await?;
        let Some(read) = read.filter(|z| !z.hostnames.is_empty()) else {
            return Ok(a.clone());
        };
        let (host, _) = self.files_host(a).await?;
        self.change(zone, &a.owner, |a| {
            a.hostname = read.host(&host).map(|_| host.clone())
        })
    }

    /// The project is gone. Origin feeds the zone no more since that moment
    /// ([`Cdn::origin_zone`]); the zone refuses what it has cached from the first step on.
    pub(super) async fn retire(&self, zone: ZoneId, t: &CdnRetirement, now: u64) -> Step {
        if !t.checked {
            let note = "taken for a project that was deleted before the zone was used";
            self.store.cdn_park(zone.get(), Some(note), now)?;
            return Ok(());
        }
        match self.look(zone, None).await {
            // Its name may still be in DNS, so what follows is the same.
            Ok(None) => {}
            _ => self.stop(zone, Cap::LOWEST).await?,
        }
        // Its last bytes, for the bill. They are no reason to keep it.
        if let Err(e) = self.poll_figures(zone, now).await {
            tracing::warn!(%zone, "cdn: a retiring zone's usage can't be read: {e}");
        }
        if let Some(host) = &t.hostname {
            let note = |clear| {
                if clear != t.dns_clear_unix {
                    self.store.cdn_retiring_dns_clear(zone.get(), clear)?;
                }
                Ok(())
            };
            self.dns_away(zone, host, t.dns_clear_unix, now, note)
                .await?;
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

    async fn close(&self, zone: ZoneId, host: Option<&str>, wanted: &Wanted) -> Step<Closed> {
        let Some(read) = self.look(zone, None).await? else {
            return Ok(Closed::Gone);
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

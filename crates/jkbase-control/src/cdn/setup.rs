//! Taking a zone into service. The order is what makes it safe: the zone refuses every request
//! until it has its settings, its cap, its hostname and its certificate, each read back.

use super::*;
use jkbase_cdn::Certificate;
use sha2::{Digest, Sha256};

const OVER: &str = "this month's CDN budget is used up, or 0";
/// What is known of the use is too little to give more on.
pub(super) const UNSURE: &str = "part of this month's use can't be read, so the zone is given no \
                                 more than it had (docs/cdn-operations.md, \"Damaged records\")";

impl Cdn {
    /// Look at a zone just taken. **Nothing is changed in one that isn't unused** (P0-CDN-8): it
    /// may be serving somebody.
    pub(super) async fn check_unused(&self, zone: ZoneId, a: &CdnAssignment, now: u64) -> Step {
        let Some(why) = self.why_used(zone).await? else {
            // From here on what is in the zone is ours, a half-done setup included. On record
            // whatever was chosen since: it stays true.
            self.change(zone, &a.owner, |a| {
                a.checked = true;
                if a.phase == CdnPhase::Taken {
                    a.phase = CdnPhase::SettingUp;
                }
            })?;
            return Ok(());
        };
        tracing::error!(%zone, "cdn: a free zone can't be used ({why}); it is parked, look at it");
        let left = |a: &CdnAssignment| matches!(a.phase, CdnPhase::Leaving { .. } | CdnPhase::Off);
        let wants = (self.store.cdn_zone_of(&a.owner.project_id)?)
            .is_some_and(|(z, a)| z == zone.get() && !left(&a));
        self.store.cdn_park(zone.get(), Some(&why), now)?;
        if !wants {
            return Ok(());
        }
        // The project still wants one. `Cdn::switch_on` goes on with it, or the next pass.
        if let Err(refusal) = self.store.cdn_take_zone(&a.owner.project_id, now)? {
            tracing::error!(project_id = %a.owner.project_id, "cdn: no other zone: {refusal}");
        }
        Ok(())
    }

    /// Move to `to`, unless somebody chose another way since `a` was read (switched off, say).
    pub(super) fn go(&self, zone: ZoneId, a: &CdnAssignment, to: CdnPhase) -> Step {
        let from = a.phase;
        self.change(zone, &a.owner, |a| {
            if a.phase == from {
                a.phase = to;
            }
        })?;
        Ok(())
    }

    pub(super) async fn set_up(&self, zone: ZoneId, a: &CdnAssignment, now: u64) -> Step {
        // Set up before, and that broke off or was undone half-way, or isn't on record at all: it
        // may be open, and DNS may lead there. Before anything that may end this early.
        if self.shut(zone, a, now).await?.is_none() {
            return failed("the provider has no such zone any more: switch the CDN off and on");
        }
        let left = self.left(zone, a, now)?;
        if left.over {
            return Err(CdnTrouble::Waiting(OVER.into()));
        }
        if !left.sure {
            return failed(UNSURE);
        }
        self.may_give()?;
        // Asked first: without it there is nothing to set up for, and nothing is touched.
        let (host, cert) = self.files_host(a).await?;
        let blocked = self.wanted(zone, a, true)?;
        // Found unused once, which may be a while ago.
        only_ours(&self.provider.read(zone, None).await?, Some(&host))?;
        self.provider.configure(zone, &blocked).await?;
        // On record before the zone has it, so that switching off or deleting takes it off again
        // whatever happens in between.
        self.change(zone, &a.owner, |a| a.hostname = Some(host.clone()))?;
        // Whatever an earlier time of service left.
        self.provider.purge_zone(zone).await?;
        self.change(zone, &a.owner, |a| a.raised_unix = Some(now))?;
        let read = self.confirm_cap(zone, &blocked, left.cap).await?;
        only_ours(&read, Some(&host))?;
        as_wanted(&read)?;
        self.attach(zone, a, &read, &host, &cert).await?;
        self.open(zone, a, left.cap).await?;
        self.change(zone, &a.owner, |a| {
            (a.over_budget, a.stopped) = (false, None)
        })?;
        self.go(zone, a, CdnPhase::Ready)
    }

    /// The files hostname and its certificate, now.
    pub(super) async fn files_host(&self, a: &CdnAssignment) -> Step<(String, Certificate)> {
        let host = self.files_name(a).await?;
        let cert = self.files.certificate(&a.owner.project_id).await;
        Ok((host, cert.map_err(CdnTrouble::Waiting)?))
    }

    /// The files hostname, now.
    pub(super) async fn files_name(&self, a: &CdnAssignment) -> Step<String> {
        let host = self.files.hostname(&a.owner.project_id).await;
        let host = host.map_err(CdnTrouble::Waiting)?;
        if a.hostname.as_ref().is_some_and(|had| *had != host) {
            return failed(
                "the project's files address has another name now: switch the CDN off and on again",
            );
        }
        if host.eq_ignore_ascii_case(&self.origin_host) {
            return failed("the project's files address is the one the CDN fetches from");
        }
        Ok(host)
    }

    /// Put `host` and its certificate on, where `read` hasn't them, and record the certificate.
    /// The caller has confirmed the cap (P0-CDN-5).
    pub(super) async fn attach(
        &self,
        zone: ZoneId,
        a: &CdnAssignment,
        read: &Zone,
        host: &str,
        cert: &Certificate,
    ) -> Step {
        let print = fingerprint(cert);
        let has = read.host(host);
        let certified = has.is_some_and(|h| h.certificate && h.force_https);
        if certified && a.certificate.as_ref() == Some(&print) {
            return Ok(());
        }
        if has.is_none() {
            self.provider.add_hostname(zone, host).await?;
        }
        self.provider.set_certificate(zone, host, cert).await?;
        let read = self.provider.read(zone, None).await?;
        if !(read.host(host)).is_some_and(|h| h.certificate && h.force_https) {
            return failed("the provider didn't keep the hostname's certificate");
        }
        self.change(zone, &a.owner, |a| a.certificate = Some(print))?;
        Ok(())
    }

    /// Let requests through, and check that this and everything else holds.
    pub(super) async fn open(&self, zone: ZoneId, a: &CdnAssignment, cap: Cap) -> Step<Zone> {
        self.provider.set_blocked(zone, false).await?;
        let read = self
            .provider
            .read(zone, Some(&self.wanted(zone, a, false)?))
            .await?;
        as_wanted(&read)?;
        if read.cap != cap.get() {
            return failed("the zone's monthly cap changed while it was being opened");
        }
        Ok(read)
    }

    /// Everything is ready: let visitors come, if the budget lets them (P0-CDN-9). They may be
    /// coming already: DNS was changed and the answer lost, or never led away since the CDN was
    /// last on.
    pub(super) async fn make_public(&self, zone: ZoneId, a: &CdnAssignment, now: u64) -> Step {
        let Some(host) = &a.hostname else {
            return self.go(zone, a, CdnPhase::SettingUp);
        };
        self.keep(zone, a, now).await?;
        if self.change(zone, &a.owner, |_| ())?.over_budget {
            return Err(CdnTrouble::Waiting(OVER.into()));
        }
        self.may_give()?;
        let read = self.provider.read(zone, None).await?;
        self.dns.forget(zone);
        let pointed = self.files.point_at_zone(host, &read.cname).await;
        pointed.map_err(CdnTrouble::Failed)?;
        tracing::info!(project_id = %a.owner.project_id, %zone, "cdn: serving");
        self.go(zone, a, CdnPhase::Serving)
    }
}

/// The zone reads back as asked for.
pub(super) fn as_wanted(read: &Zone) -> Step {
    if read.differences.is_empty() {
        return Ok(());
    }
    failed(format!(
        "the provider didn't keep these settings: {}",
        read.differences.join(", ")
    ))
}

/// Nobody else's hostname is on the zone.
pub(super) fn only_ours(read: &Zone, ours: Option<&str>) -> Step {
    let other = |h: &&jkbase_cdn::ZoneHost| !ours.is_some_and(|o| h.name.eq_ignore_ascii_case(o));
    match read.hostnames.iter().find(other) {
        None => Ok(()),
        Some(h) => failed(format!(
            "the zone has a hostname jkbase didn't put there ({}): look at it by hand",
            h.name
        )),
    }
}

fn fingerprint(cert: &Certificate) -> String {
    let sum = Sha256::digest(cert.chain_pem.as_bytes());
    sum.iter().map(|b| format!("{b:02x}")).collect()
}

//! How long a zone keeps a hostname after DNS stopped naming it (P0-CDN-7).

use super::*;
use tokio::time::Instant;

/// From when DNS no longer names the zone until its hostname comes off: twice the TTL the record
/// may have ([`FilesAddress::point_at_zone`]).
pub const DNS_WAIT_SECS: u64 = 600;

/// Since when nobody can be told of a zone, by a clock that can't be set: with the time of day, a
/// jump forward would end the wait while resolvers still have the old answer. Only in memory: after
/// a restart nobody knows how long that was, so the wait starts anew.
pub(super) struct DnsWaits {
    start: Instant,
    since: Mutex<HashMap<u64, u64>>,
    /// Go by the time of day the caller says instead, so that a test needn't wait.
    #[cfg(test)]
    pub as_told: bool,
}

impl Default for DnsWaits {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            since: Default::default(),
            #[cfg(test)]
            as_told: false,
        }
    }
}

impl DnsWaits {
    fn seconds(&self, _now: u64) -> u64 {
        #[cfg(test)]
        if self.as_told {
            return _now;
        }
        self.start.elapsed().as_secs()
    }

    /// DNS leads to the zone, or is about to.
    pub fn forget(&self, zone: ZoneId) {
        lock(&self.since).remove(&zone.get());
    }
}

impl Cdn {
    /// Lead `host` away from the zone, and wait until no resolver has the old answer. Asked again
    /// each time: a record that came back starts the wait anew. `clear` is what is on record, of
    /// this wait; `note` records it anew.
    pub(super) async fn dns_away(
        &self,
        zone: ZoneId,
        host: &str,
        clear: Option<u64>,
        now: u64,
        note: impl FnOnce(Option<u64>) -> Step,
    ) -> Step {
        if clear.is_none() {
            // Another wait's.
            self.dns.forget(zone);
        }
        let away = self.files.point_away(host).await;
        if !away.map_err(CdnTrouble::Failed)? {
            self.dns.forget(zone);
            note(None)?;
            return Err(CdnTrouble::Until(
                "DNS still sends visitors to the CDN".into(),
                now + DNS_WAIT_SECS,
            ));
        }
        note(Some(clear.unwrap_or(now)))?;
        let clock = self.dns.seconds(now);
        let since = *lock(&self.dns.since).entry(zone.get()).or_insert(clock);
        match DNS_WAIT_SECS.saturating_sub(clock.saturating_sub(since)) {
            0 => Ok(()),
            left => Err(CdnTrouble::Until(
                "DNS leads away from the CDN; waiting for the old answers to run out".into(),
                now + left,
            )),
        }
    }
}

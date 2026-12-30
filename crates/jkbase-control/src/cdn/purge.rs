//! Sending out what [`crate::store::CdnPurges`] holds. One purge a zone and round, so that nobody
//! waits behind somebody else's whole bucket; the provider's account-wide limits are the
//! provider's to keep ([`jkbase_cdn::purge_limit`]).

use super::*;
use crate::store::CdnPurge;

const RETRY_EVERY: Duration = Duration::from_secs(30);

impl Cdn {
    /// Note that `what` of `project_id`'s files changed or may no longer be seen. On record when
    /// this returns, and sent soon after. Call it once the change can be read from origin, before
    /// reporting it done: a purge sent sooner would let the old file be cached again.
    pub fn purge(&self, project_id: &str, what: CdnPurge) -> anyhow::Result<()> {
        self.store.cdn_add_purge(project_id, what).map(drop)
    }

    /// One round. Returns whether it is worth another at once.
    pub(super) async fn purge_round(&self) -> anyhow::Result<bool> {
        let mut again = false;
        for (zone_id, what, n) in self.store.cdn_next_purges(crate::auth::timestamp())? {
            let Some(zone) = ZoneId::new(zone_id) else {
                continue;
            };
            // Its row goes when it is parked, and it is purged whole on the way there.
            let Some(CdnZoneRow {
                state: CdnZoneState::Assigned(a),
                ..
            }) = self.store.cdn_zone(zone_id)?
            else {
                continue;
            };
            // One that isn't kept open while held is purged whole before it opens.
            if !self.is_kept(zone_id, &a) {
                continue;
            }
            let whole = what == CdnPurge::Everything;
            // Bunny refuses an address that is on no zone, and goes on for a minute once the zone
            // has it (measured). So it waits on record. Nothing old comes back: setting up shuts the
            // zone and purges it whole before it opens. If it was still open (switched on again
            // half-way off, or after a restore), what is cached runs out by itself meanwhile.
            let unnamed =
                a.certificate.is_none() && matches!(a.phase, CdnPhase::Taken | CdnPhase::SettingUp);
            if !whole && unnamed {
                continue;
            }
            let sent = match (&a.hostname, what) {
                // No hostname: nothing is served, and setting one up begins with a purge.
                (None, _) => Ok(()),
                (Some(_), CdnPurge::Everything) => self.provider.purge_zone(zone).await,
                (Some(host), CdnPurge::File(path)) => self.provider.purge_file(host, &path).await,
            };
            match sent {
                Ok(()) => {
                    self.store.cdn_purge_done(zone_id, n)?;
                    again = true;
                }
                // Asking again won't help, and the old file must go.
                Err(jkbase_cdn::CdnError::Refused { .. } | jkbase_cdn::CdnError::Invalid(_))
                    if !whole =>
                {
                    let id = &a.owner.project_id;
                    tracing::warn!(%zone, "cdn: a file's purge was refused; purging the whole zone");
                    self.store.cdn_add_purge(id, CdnPurge::Everything)?;
                    again = true;
                }
                Err(e) => tracing::error!(%zone, "cdn: a purge failed and will be repeated: {e}"),
            }
        }
        Ok(again)
    }
}

/// Send purges as they come.
pub async fn purge_loop(cdn: Arc<Cdn>) {
    loop {
        match cdn.purge_round().await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => tracing::error!(error = %e, "cdn: can't read what is to be purged"),
        }
        let _ = tokio::time::timeout(RETRY_EVERY, cdn.store.cdn_purges_asked().notified()).await;
    }
}

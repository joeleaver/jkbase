//! What the CDN needs of the files address (`<project>.files.<domain>`), and what it offers it. The
//! server joins the two.

use super::Cdn;
use crate::api::ct_eq;
use crate::store::{CdnAssignment, CdnPhase, CdnZoneState};
use async_trait::async_trait;
use jkbase_cdn::Certificate;
use std::collections::HashMap;

/// What attaching a project's files address to its zone takes. Every call may be repeated.
#[async_trait]
pub trait FilesAddress: Send + Sync {
    /// The project's files hostname, lowercase. Apart from its certificate, which may be lost with a
    /// disk: whether a zone is the project's is told by the name.
    async fn hostname(&self, project_id: &str) -> Result<String, String>;

    /// The certificate to serve that name with now. Asked often: a renewed one is uploaded on the
    /// next pass.
    async fn certificate(&self, project_id: &str) -> Result<Certificate, String>;

    /// Make `host`'s one public DNS record a CNAME to `cname`, with a TTL of 5 minutes at most.
    async fn point_at_zone(&self, host: &str, cname: &str) -> Result<(), String>;

    /// Make `host` lead to jkbase again, or nowhere. `true` once public DNS answers so: from then
    /// on this waits out the TTL ([`super::DNS_WAIT_SECS`]) before the zone lets go of
    /// the name. For a tenant's own domain, `false` for as long as their record names the zone.
    /// An error for a name that is no files address: it is asked for whatever a deleted project's
    /// zone has.
    async fn point_away(&self, host: &str) -> Result<bool, String>;
}

/// Who a fetch with a valid origin secret is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OriginZone {
    /// The project, whatever `Host` says.
    pub project_id: String,
    /// What to count the bytes sent under (`Store::cdn_add_origin_bytes`), not against the
    /// project's bandwidth.
    pub zone_id: u64,
    /// The budget has room. If not, refuse the fetch: origin's bytes are spent here, where the
    /// provider's cap doesn't count them.
    pub may_fetch: bool,
}

/// Every zone that origin answers, as of one look at the records. A request is told from the copy, not
/// from the store: strangers may send as many as they like. No `Debug`: it holds the secrets.
#[derive(Default)]
pub struct OriginZones(HashMap<u64, (String, OriginZone)>);

impl OriginZones {
    /// Check the value of [`jkbase_common::cdn::ORIGIN_SECRET_HEADER`]. `None`: not one of our
    /// zones, so refuse.
    pub fn of(&self, header: &str) -> Option<&OriginZone> {
        let (id, _) = header.split_once('.')?;
        // One spelling per id: `+7` and `007` parse too.
        let zone_id: u64 = id.parse().ok().filter(|n: &u64| n.to_string() == id)?;
        let (right, zone) = self.0.get(&zone_id)?;
        ct_eq(header.as_bytes(), right.as_bytes()).then_some(zone)
    }

    pub fn may_fetch(&self, zone_id: u64) -> bool {
        self.0.get(&zone_id).is_some_and(|(_, z)| z.may_fetch)
    }
}

impl Cdn {
    /// The zones that origin answers. Take it anew every second or so: a deleted project's zone
    /// isn't in it. One whose record can't be read isn't either.
    pub fn origin_zones(&self, now: u64) -> anyhow::Result<OriginZones> {
        let mut zones = HashMap::new();
        for row in self.store.cdn_zones()? {
            let CdnZoneState::Assigned(a) = row.state else {
                continue;
            };
            // Not if the project of that name is another by now, or none.
            let its = self.store.cdn_zone_of(&a.owner.project_id);
            if !matches!(its, Ok(Some((id, _))) if id == row.zone_id) {
                continue;
            }
            let zone = OriginZone {
                may_fetch: self.may_fetch(row.zone_id, &a, now),
                zone_id: row.zone_id,
                project_id: a.owner.project_id.clone(),
            };
            zones.insert(row.zone_id, (a.origin_header(row.zone_id), zone));
        }
        Ok(OriginZones(zones))
    }

    #[cfg(test)]
    pub(super) fn origin_zone(&self, header: &str, now: u64) -> Option<OriginZone> {
        self.origin_zones(now).unwrap().of(header).cloned()
    }

    fn may_fetch(&self, zone_id: u64, a: &CdnAssignment, now: u64) -> bool {
        let left =
            || anyhow::Ok(self.store.cdn_spent(&a.owner, now)?.used_bytes() < self.budget(a)?);
        let serves = !a.over_budget && a.phase != CdnPhase::Off;
        serves && self.is_kept(zone_id, a) && left().unwrap_or(false)
    }
}

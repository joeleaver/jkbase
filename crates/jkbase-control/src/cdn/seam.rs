//! What the CDN needs of the files address (`<project>.files.<domain>`), and what it offers it.
//! That address is built apart from this; until it is joined up, [`NoFilesAddress`] stands here
//! and a zone is set up only as far as it goes without a hostname.

use super::Cdn;
use crate::api::ct_eq;
use crate::store::{CdnAssignment, CdnPhase, CdnZoneState};
use async_trait::async_trait;
use jkbase_cdn::Certificate;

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

/// There is no files address yet.
pub struct NoFilesAddress;

const NOT_YET: &str = "this server has no files address yet, so the zone has nothing to serve";

#[async_trait]
impl FilesAddress for NoFilesAddress {
    async fn hostname(&self, _: &str) -> Result<String, String> {
        Err(NOT_YET.into())
    }

    async fn certificate(&self, _: &str) -> Result<Certificate, String> {
        Err(NOT_YET.into())
    }

    async fn point_at_zone(&self, _: &str, _: &str) -> Result<(), String> {
        Err(NOT_YET.into())
    }

    /// Never asked for a name it didn't give.
    async fn point_away(&self, _: &str) -> Result<bool, String> {
        Err(NOT_YET.into())
    }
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

impl Cdn {
    /// Check the value of [`jkbase_common::cdn::ORIGIN_SECRET_HEADER`] on a request to origin.
    /// `None`: not one of our zones, so answer as if the header weren't there, or refuse. Reads
    /// the store each time, so a deleted project's zone gets nothing from that moment on.
    pub fn origin_zone(&self, header: &str, now: u64) -> Option<OriginZone> {
        let (id, _) = header.split_once('.')?;
        // One spelling per id: `+7` and `007` parse too.
        let zone_id: u64 = id.parse().ok().filter(|n: &u64| n.to_string() == id)?;
        let CdnZoneState::Assigned(a) = self.store.cdn_zone(zone_id).ok()??.state else {
            return None;
        };
        if !ct_eq(header.as_bytes(), a.origin_header(zone_id).as_bytes()) {
            return None;
        }
        // Not if the project of that name is another by now.
        let (now_its, _) = self.store.cdn_zone_of(&a.owner.project_id).ok()??;
        if now_its != zone_id {
            return None;
        }
        Some(OriginZone {
            may_fetch: self.may_fetch(zone_id, &a, now),
            project_id: a.owner.project_id,
            zone_id,
        })
    }

    fn may_fetch(&self, zone_id: u64, a: &CdnAssignment, now: u64) -> bool {
        let left =
            || anyhow::Ok(self.store.cdn_spent(&a.owner, now)?.used_bytes() < self.budget(a)?);
        let serves = !a.over_budget && a.phase != CdnPhase::Off;
        serves && self.is_kept(zone_id, a) && left().unwrap_or(false)
    }
}

//! The files address as the CDN's origin: one host of its own, on which a request is served for the
//! project whose zone proves itself, and for nobody else.
//!
//! - **The secret says whose files these are**, not `Host` and not the path, and past it the same
//!   rules hold as for any stranger: public files alone. Without a valid one nothing is looked up.
//!   Strangers may try as many as they like, so [`CdnOrigin`] answers from memory.
//! - **Limits apart from the visitors'** ([`FilesConfig::for_cdn`]), in an instance of their own:
//!   the CDN's fetches take none of a visitor's requests, places, threads or disk budget. They are
//!   bounded all the same, for a visitor decides what the CDN asks for: made-up names, or
//!   ranges, arrive here as genuine fetches. Past a limit it is 503, which isn't the visitor's doing.
//! - **Bytes count under the zone**, whose budget pays for them.
//! - **What was read before a change must not end up in the cache.** Whoever changes a file marks the
//!   fetches of it ([`CdnFetch::is_stale`]) before the purge goes out, and each breaks off here, an
//!   overwritten file's too. The direct address sends that one to its end.
//! - **One spelling is kept.** A purge names one path, so an answer under any other goes out as not
//!   to be cached ([`file_path`]).

use super::response::{no_store, refuse, refuse_for_now};
use super::{FilesAddress, FilesConfig, FilesStats, Inner, PublicFiles, Requests, asked, bump};
use crate::body::ProxyBody;
use crate::edge::EdgeMeter;
use hyper::{Request, Response, StatusCode};
use jkbase_common::cdn::file_path;
use jkbase_common::served_deployment::ServedDeployments;
use std::sync::Arc;

/// Fetches a second by all zones together, and at once after a quiet spell.
const ALL_REQUESTS_PER_SEC: u32 = 2000;
const ALL_REQUEST_BURST: u32 = 4000;

/// Whose zone sent a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdnZone {
    pub project: String,
    /// What its bytes count under.
    pub zone_id: u64,
    /// Its budget has room.
    pub may_fetch: bool,
}

/// What the address asks of the CDN's records (the server's). Nothing here may block or read the
/// disk: it is asked on the runtime, for whatever strangers send.
pub trait CdnOrigin: Send + Sync + 'static {
    /// The zone that `secret` proves.
    fn zone(&self, secret: &str) -> Option<CdnZone>;
    /// Whether the zone may still be sent anything.
    fn may_fetch(&self, zone_id: u64) -> bool;
    /// `path` ([`file_path`]) of the project is about to be looked up. Hold it until the last byte is out.
    fn fetch(&self, project: &str, path: String) -> Box<dyn CdnFetch>;
}

pub trait CdnFetch: Send + Sync {
    /// The file was changed or closed since this began.
    fn is_stale(&self) -> bool;
}

impl FilesConfig {
    /// The limits for the CDN's fetches, beside the visitors' in `self`. A zone asks once for what
    /// many visitors want, so it needs fewer places than they do.
    fn for_cdn(&self) -> Self {
        let mut cfg = self.clone();
        cfg.requests_per_sec = 500;
        cfg.request_burst = 1000;
        cfg.limits.bodies_per_project = 256;
        cfg.limits.max_bodies = 1024;
        cfg.versions = 128 * 1024 * 1024;
        cfg
    }
}

/// A fetch under way, as part of what is sent.
pub(super) struct Fetch {
    origin: Arc<dyn CdnOrigin>,
    zone_id: u64,
    /// The zone's id, as the meter's key.
    pub(super) counted: Arc<str>,
    running: Box<dyn CdnFetch>,
}

impl Fetch {
    pub(super) fn ended(&self) -> Option<&'static str> {
        if self.running.is_stale() {
            return Some("the file was changed, and what is sent would stay in the CDN");
        }
        (!self.origin.may_fetch(self.zone_id)).then_some("the zone may fetch no more")
    }
}

pub(super) struct Origin {
    host: String,
    gate: Arc<dyn CdnOrigin>,
    files: Arc<Inner>,
    /// All zones' requests, under one name.
    together: Requests,
}

impl Origin {
    async fn answer<B>(&self, secret: Option<&str>, req: &Request<B>) -> Response<ProxyBody> {
        let Some(zone) = secret.and_then(|s| self.gate.zone(s)) else {
            return refuse(StatusCode::FORBIDDEN);
        };
        if !zone.may_fetch {
            return refuse_for_now(StatusCode::SERVICE_UNAVAILABLE);
        }
        // The project's first: past it, it takes nothing of what all share.
        if !(self.files.requests.turn(&zone.project) && self.together.turn("")) {
            bump(&self.files.counters.limited);
            return refuse_for_now(StatusCode::SERVICE_UNAVAILABLE);
        }
        let (bucket, key) = match asked(req) {
            Ok(Some(file)) => file,
            Ok(None) => return refuse(StatusCode::NOT_FOUND),
            Err(status) => return refuse(status),
        };
        let path = file_path(&bucket, &key);
        let kept = req.uri().path() == path;
        let fetch = Fetch {
            origin: self.gate.clone(),
            zone_id: zone.zone_id,
            counted: zone.zone_id.to_string().into(),
            // Before the lookup, or a change in between would go unseen.
            running: self.gate.fetch(&zone.project, path),
        };
        let its = (bucket, key);
        let mut resp = self.files.serve(&zone.project, its, Some(fetch), req).await;
        if !kept {
            no_store(resp.headers_mut());
        }
        resp
    }
}

impl FilesAddress {
    /// Also answer the CDN, on `host` (normalized).
    pub fn with_cdn(
        mut self,
        host: &str,
        gate: Arc<dyn CdnOrigin>,
        store: Arc<dyn PublicFiles>,
        served: ServedDeployments,
    ) -> std::io::Result<Self> {
        let apart = Self::new(self.inner.cfg.for_cdn(), store, served)?;
        self.cdn = Some(Arc::new(Origin {
            host: host.into(),
            gate,
            files: apart.inner,
            together: Requests::new(ALL_REQUESTS_PER_SEC, ALL_REQUEST_BURST),
        }));
        Ok(self)
    }

    /// Whether `hostname` (normalized) is where the CDN fetches from.
    pub(crate) fn is_cdn_origin(&self, hostname: &str) -> bool {
        self.cdn.as_ref().is_some_and(|cdn| cdn.host == hostname)
    }

    /// The answer to `req`, sent to that host with `secret`.
    pub async fn answer_cdn<B>(
        &self,
        secret: Option<&str>,
        req: &Request<B>,
    ) -> Response<ProxyBody> {
        match &self.cdn {
            Some(cdn) => cdn.answer(secret, req).await,
            None => refuse(StatusCode::NOT_FOUND),
        }
    }

    /// What zones were sent, by their ids.
    pub fn cdn_meter(&self) -> Option<&EdgeMeter> {
        self.cdn.as_ref().map(|cdn| &cdn.files.meter)
    }

    /// [`Self::drain_stats`] of the CDN's fetches.
    pub fn drain_cdn_stats(&self) -> FilesStats {
        let cdn = self.cdn.as_ref();
        cdn.map(|cdn| cdn.files.counters.drain())
            .unwrap_or_default()
    }
}

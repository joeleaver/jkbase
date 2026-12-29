use crate::{Cap, Certificate, Month, Wanted, Zone, ZoneId, ZoneUsage};
use async_trait::async_trait;

/// Why a provider call failed. No variant can hold a key, a header or a request's content: these
/// are logged, stored and shown to the operator.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CdnError {
    #[error("{call}: the CDN provider has no such zone")]
    NotFound { call: &'static str },
    #[error("{call}: the CDN provider's key isn't valid for this (HTTP {status})")]
    Forbidden { call: &'static str, status: u16 },
    #[error("{call}: the CDN provider refused it (HTTP {status}{code})")]
    Refused {
        call: &'static str,
        status: u16,
        /// The provider's own error name, as ` name`, or empty.
        code: String,
    },
    #[error("{call}: the CDN provider's rate limit is reached")]
    RateLimited { call: &'static str },
    #[error("{call}: the CDN provider can't be reached ({why})")]
    Unreachable {
        call: &'static str,
        why: &'static str,
    },
    #[error("{call}: the CDN provider's answer makes no sense ({why})")]
    BadAnswer {
        call: &'static str,
        why: &'static str,
    },
    /// Refused here, before anything was sent.
    #[error("{0}")]
    Invalid(&'static str),
}

/// The calls the server makes on a zone it holds. Every one may be repeated: a caller that crashed
/// or lost the answer makes it again.
#[async_trait]
pub trait CdnProvider: Send + Sync {
    /// The zone now, compared with `wanted` if given.
    async fn read(&self, zone: ZoneId, wanted: Option<&Wanted>) -> Result<Zone, CdnError>;

    /// Make the zone as `wanted`: every setting, rule and the token key, and nothing of anyone
    /// else's left. A block goes on before the rest and comes off after it. Not the cap, nor
    /// hostnames.
    async fn configure(&self, zone: ZoneId, wanted: &Wanted) -> Result<(), CdnError>;

    /// Refuse every request, or stop doing so. Changes nothing else.
    async fn set_blocked(&self, zone: ZoneId, blocked: bool) -> Result<(), CdnError>;

    /// Takes effect without purging anything or stopping the zone.
    async fn set_cap(&self, zone: ZoneId, cap: Cap) -> Result<(), CdnError>;

    async fn add_hostname(&self, zone: ZoneId, host: &str) -> Result<(), CdnError>;

    /// Upload `cert` for a hostname the zone has, and answer plain HTTP there with a redirect.
    async fn set_certificate(
        &self,
        zone: ZoneId,
        host: &str,
        cert: &Certificate,
    ) -> Result<(), CdnError>;

    /// A hostname the zone doesn't have counts as removed.
    async fn remove_hostname(&self, zone: ZoneId, host: &str) -> Result<(), CdnError>;

    async fn purge_zone(&self, zone: ZoneId) -> Result<(), CdnError>;

    /// Purge one file. **The provider takes any address in the account**, so `host` must be one
    /// recorded for a zone of ours. `path` is as sent on the wire, percent-encoded, no query.
    async fn purge_file(&self, host: &str, path: &str) -> Result<(), CdnError>;

    async fn usage(&self, zone: ZoneId, month: &Month) -> Result<ZoneUsage, CdnError>;
}

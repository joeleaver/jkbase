//! What jkbase-server may ask of a CDN provider (docs/static-edge-cdn-design.md, "The CDN"), with
//! Bunny behind it ([`bunny`]) and an in-memory stand-in for tests ([`stand_in`]).
//!
//! The provider account is shared with other projects of the platform's owner, and it tops itself
//! up, so two things are made impossible here rather than checked by callers:
//!
//! - **P0-CDN-1: no zone is ever found, made or deleted.** [`CdnProvider`] has no call for it.
//!   Every call names one [`ZoneId`], and the control store's own records are where those come from.
//! - **P0-CDN-2: no zone is ever set to spend without limit.** 0 means that at Bunny. A [`Cap`]
//!   can't be 0, and it is the only thing a cap can be set from.

pub mod bunny;
mod provider;
pub mod purge_limit;
#[cfg(any(test, feature = "test-support"))]
pub mod stand_in;
mod types;

pub use provider::{CdnError, CdnProvider};
pub use types::{
    Cap, Certificate, Month, Secret, TokenKey, Wanted, Zone, ZoneHost, ZoneId, ZoneUsage,
};

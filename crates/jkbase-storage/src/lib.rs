//! Projects' files on this platform: the S3 service tenants reach at `storage.{domain}`
//! ([`objectstore_service`]), the copies of cold files at a provider ([`slow_remote`]), and the count of
//! what was sent off-host ([`files_ledger`]).
//!
//! The ledger is here, below both who sends (the backup job) and who deletes a project's files
//! (`objectstore_service::slow::handover`): what a deleted project has at a provider is counted before its
//! index goes (P0-LED-2), whatever is wired up.

mod cdn_purge;
pub mod files_ledger;
pub mod objectstore_service;
pub mod slow_remote;

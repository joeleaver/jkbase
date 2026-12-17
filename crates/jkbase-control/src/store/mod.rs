//! The control-plane store: one redb database holding every project, tenant, deployment,
//! domain, key and quota record. [`Store`] is split by responsibility across the submodules
//! below, each adding its own `impl Store` block; the on-disk schema lives in `tables`.

use crate::auth::{self, ApiToken, Tenant};
use crate::jose;
use anyhow::{Context, Result};
use base64::Engine;
use jkbase_common::routing::is_wildcard_key;
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

mod access_keys;
mod auth_keys;
mod builds;
mod data_keys;
mod db_access;
mod db_backups;
mod deployments;
mod domain_claims;
mod domains;
mod hosts;
mod l4_ports;
mod mail_domain_sweep;
mod mail_domains;
mod mail_events;
mod mail_inbound;
mod mail_inbound_gate;
mod mail_gateway;
mod mail_keys;
mod mail_ledger;
mod mail_marketing;
mod mail_platform;
mod mail_confirm;
mod mail_reports;
mod mail_resub;
mod mail_tenant_events;
mod mail_unsub;
mod mail_outbound;
mod mail_sends;
mod projects;
mod tombstones;
mod quota;
mod remote_delete_queue;
mod repo_triggers;
mod schedules;
mod secrets;
mod served_deployments;
mod slow_ledger;
mod slow_set;
mod tables;
mod tenants;
mod txn;
mod usage;
mod vm_slots;

pub use access_keys::*;
pub use auth_keys::*;
pub use builds::*;
pub use data_keys::*;
pub use db_access::*;
pub use db_backups::*;
pub use deployments::*;
pub use domain_claims::*;
pub use domains::*;
pub use hosts::*;
pub use l4_ports::*;
pub use mail_domain_sweep::*;
pub use mail_domains::*;
pub use mail_events::*;
pub use mail_inbound::*;
pub use mail_gateway::*;
pub use mail_keys::*;
pub use mail_marketing::*;
pub use mail_platform::*;
pub use mail_resub::*;
pub use mail_tenant_events::*;
pub use mail_unsub::*;
pub use mail_outbound::*;
pub use mail_sends::*;
pub use projects::*;
pub use tombstones::*;
pub use quota::*;
pub use remote_delete_queue::*;
pub use repo_triggers::*;
pub use schedules::*;
pub use secrets::*;
pub use served_deployments::*;
pub use slow_ledger::*;
pub use slow_set::SlowSetRow;
pub use usage::*;
pub use vm_slots::*;
use tables::*;
use txn::ReadTxn;

#[derive(Clone)]
pub struct Store {
    db: Arc<Database>,
    /// Test-only: makes the next slow-set writes fail, to prove the deploy's commit point
    /// undoes itself when the store refuses the write ([`Store::fail_slow_set_writes`]).
    #[cfg(any(test, feature = "test-support"))]
    slow_set_write_fault: Arc<std::sync::atomic::AtomicBool>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Database::create(path).context("failed to open database")?;

        let txn = db.begin_write()?;
        let _ = txn.open_table(PROJECTS)?;
        let _ = txn.open_table(VM_ALLOCATIONS)?;
        let _ = txn.open_table(TENANTS)?;
        let _ = txn.open_table(API_TOKENS)?;
        let _ = txn.open_table(SECRETS)?;
        let _ = txn.open_table(SNAPSHOTS)?;
        let _ = txn.open_table(DEPLOYMENTS)?;
        let _ = txn.open_table(BUILDS)?;
        let _ = txn.open_table(DOMAINS)?;
        let _ = txn.open_table(WILDCARD_DOMAINS)?;
        let _ = txn.open_table(PLATFORM_SECRETS)?;
        let _ = txn.open_table(TENANT_ACME_ORDERS)?;
        let _ = txn.open_table(CLAIM_GENERATIONS)?;
        let _ = txn.open_table(SCHEDULES)?;
        let _ = txn.open_table(USAGE)?;
        let _ = txn.open_table(QUOTAS)?;
        let _ = txn.open_table(QUOTA_STATUS)?;
        let _ = txn.open_table(TENANT_QUOTAS)?;
        let _ = txn.open_table(ACCESS_KEYS)?;
        let _ = txn.open_table(ACCESS_KEYS_BY_PROJECT)?;
        let _ = txn.open_table(DB_ACCESS_KEYS)?;
        let _ = txn.open_table(DB_ACCESS_KEYS_BY_PROJECT)?;
        let _ = txn.open_table(DB_SPLICE)?;
        let _ = txn.open_table(DB_ADMIN_TOKEN)?;
        let _ = txn.open_table(DEPLOY_VERSION_HWM)?;
        let _ = txn.open_table(SERVED_DEPLOYMENTS)?;
        let _ = txn.open_table(DB_BACKUPS)?;
        let _ = txn.open_table(DB_BACKUPS_BY_PROJECT)?;
        let _ = txn.open_table(AUTH_SIGNING_KEYS)?;
        let _ = txn.open_table(AUTH_ISSUER_KEYS)?;
        let _ = txn.open_table(AUTH_ISSUER_KEYS_BY_PROJECT)?;
        let _ = txn.open_table(HOSTS)?;
        let _ = txn.open_table(PORT_ALLOCATIONS)?;
        let _ = txn.open_table(PORT_QUARANTINE)?;
        let _ = txn.open_table(L4_TRANSIT)?;
        let _ = txn.open_table(PROJECT_TOMBSTONES)?;
        let _ = txn.open_table(PROJECT_DATA_KEYS)?;
        let _ = txn.open_table(MAIL_DOMAINS)?;
        let _ = txn.open_table(MAIL_DOMAINS_BY_PROJECT)?;
        let _ = txn.open_table(MAIL_DKIM_KEYS)?;
        let _ = txn.open_table(MAIL_KEYS)?;
        let _ = txn.open_table(MAIL_KEYS_BY_PROJECT)?;
        let _ = txn.open_table(MAIL_OUTBOUND)?;
        let _ = txn.open_table(MAIL_GLOBAL)?;
        let _ = txn.open_table(MAIL_PROVISIONED)?;
        let _ = txn.open_table(MAIL_SENDS)?;
        let _ = txn.open_table(MAIL_SENDS_BY_PROJECT)?;
        let _ = txn.open_table(MAIL_PROVIDER_IDS)?;
        let _ = txn.open_table(MAIL_DAILY)?;
        let _ = txn.open_table(MAIL_SUPPRESSION)?;
        let _ = txn.open_table(MAIL_SNS_SEEN)?;
        let _ = txn.open_table(MAIL_INBOUND)?;
        let _ = txn.open_table(MAIL_INBOUND_BY_PROJECT)?;
        let _ = txn.open_table(MAIL_INBOUND_DAILY)?;
        let _ = txn.open_table(MAIL_INBOUND_SECRETS)?;
        let _ = txn.open_table(MAIL_INBOUND_RESERVED)?;
        let _ = txn.open_table(MAIL_MK_STATE)?;
        let _ = txn.open_table(MAIL_UNSUB_TOKENS)?;
        let _ = txn.open_table(MAIL_UNSUB_TOKEN_INDEX)?;
        let _ = txn.open_table(MAIL_UNSUB)?;
        let _ = txn.open_table(MAIL_MK_LISTS)?;
        let _ = txn.open_table(MAIL_MK_REACH)?;
        let _ = txn.open_table(MAIL_MK_REACH_BY_TIME)?;
        let _ = txn.open_table(MAIL_RESUB_QUEUE)?;
        let _ = txn.open_table(MAIL_RESUB_PENDING)?;
        let _ = txn.open_table(MAIL_CONFIRMS)?;
        let _ = txn.open_table(MAIL_CONF_PROVIDER_IDS)?;
        let _ = txn.open_table(MAIL_CONFIRM_TOKENS)?;
        let _ = txn.open_table(MAIL_CONF_BLOCK)?;
        let _ = txn.open_table(MAIL_BODY_COUNTS)?;
        let _ = txn.open_table(MAIL_ADMIN_FLAGS)?;
        let _ = txn.open_table(MAIL_TENANT_EVENTS)?;
        let _ = txn.open_table(MAIL_TENANT_EVENT_SEQ)?;
        let _ = txn.open_table(SLOW_SETS)?;
        let _ = txn.open_table(SLOW_LEDGER)?;
        let _ = txn.open_table(SLOW_LEDGER_SEEN)?;
        let _ = txn.open_table(REMOTE_DELETE_QUEUE)?;
        let _ = txn.open_table(REMOTE_DELETE_DUE)?;
        let backfilled = projects::backfill_generations(&txn)?;
        txn.commit()?;
        if backfilled > 0 {
            tracing::info!(count = backfilled, "minted generations for legacy project rows");
        }

        Ok(Store {
            db: Arc::new(db),
            #[cfg(any(test, feature = "test-support"))]
            slow_set_write_fault: Default::default(),
        })
    }
}

#[cfg(test)]
mod tests;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

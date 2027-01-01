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
mod access_map;
mod api_tokens;
mod auth_keys;
mod backup_booking;
mod backup_catalogue;
mod backup_ledger;
mod backup_notices;
mod backup_out_of_time;
mod backup_replaced;
mod backup_take_back;
mod backup_verdict;
mod bandwidth_block;
mod builds;
mod catalogue_read;
mod cdn_alarms;
mod cdn_budget;
mod cdn_damaged;
mod cdn_fetches;
mod cdn_mark;
mod cdn_purges;
mod cdn_zones;
mod copy_check;
mod copy_limit;
mod control_copy;
mod copy_presence;
mod data_keys;
mod db_access;
mod db_backups;
mod db_incarnation;
mod db_restores;
mod deployments;
mod disk_backup;
mod domain_claims;
mod domains;
mod earlier_vms;
mod hosts;
mod index_backup;
mod keeper_reports;
mod l4_ports;
mod mail_approval;
mod mail_disk_copy;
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
mod mail_platform_domain;
mod mail_confirm;
mod mail_reports;
mod mail_resub;
mod mail_tenant_events;
mod mail_unsub;
mod mail_outbound;
mod mail_letter_ids;
mod mail_letter_notices;
mod mail_letter_sender;
mod mail_personal;
mod mail_personal_events;
mod mail_sends;
mod mail_waiting;
mod mailbox_passwords;
mod mailbox_age;
mod mailbox_enable;
mod mailbox_export;
mod mailbox_held;
mod mailbox_held_list;
mod mailbox_log;
mod mailbox_lost;
mod mailbox_notices;
mod mailbox_off;
mod mailbox_plane;
mod mailbox_probe;
mod mailbox_rcpt;
mod mailbox_restore;
mod mailbox_restore_steps;
mod mailbox_rules;
mod mailbox_server_names;
mod mailbox_upgrade;
mod mailbox_vm;
mod mailboxes;
mod needs;
mod new_host;
mod project_limit;
mod project_owners;
mod project_writes;
mod projects;
mod tombstones;
mod quota;
mod remote_delete_queue;
mod repo_triggers;
mod schedules;
mod secrets;
mod served_deployments;
mod signups;
mod slow_ledger;
mod static_edge;
mod slow_set;
mod snapshot;
mod tables;
mod tenants;
mod token_replace;
mod txn;
mod usage;
mod usage_round;
mod vm_slots;

pub use access_keys::*;
pub use access_map::{AccessStamp, ProjectAccess};
pub use auth_keys::*;
pub use backup_catalogue::*;
pub use backup_ledger::*;
pub use backup_notices::*;
pub use backup_verdict::*;
pub use builds::*;
pub use catalogue_read::*;
pub use cdn_alarms::CdnAlarm;
pub(crate) use cdn_alarms::TOLD_SECS;
pub use cdn_budget::*;
pub use cdn_damaged::CdnDamaged;
pub use cdn_fetches::CdnFetch;
pub use cdn_mark::{CDN_MARK_FILE, CdnHold};
pub use cdn_purges::*;
pub use cdn_zones::*;
pub(crate) use cdn_zones::random_hex;
pub use copy_presence::*;
pub use data_keys::*;
pub use db_access::*;
pub use db_backups::*;
pub use db_incarnation::*;
pub use db_restores::*;
pub use deployments::*;
pub use disk_backup::*;
pub use domain_claims::*;
pub use domains::*;
pub use earlier_vms::*;
pub use hosts::*;
pub use keeper_reports::*;
pub use l4_ports::*;
pub use mail_approval::*;
pub use mail_disk_copy::*;
pub use mail_domain_sweep::*;
pub use mail_domains::*;
pub use mail_events::*;
pub use mail_inbound::*;
pub use mail_gateway::*;
pub use mail_keys::*;
pub use mail_marketing::*;
pub use mail_platform::*;
pub use mail_platform_domain::*;
pub use mail_resub::*;
pub use mail_tenant_events::*;
pub use mail_unsub::*;
pub use mail_outbound::*;
pub use mail_letter_ids::*;
pub use mail_letter_notices::*;
pub use mail_personal::*;
pub use mail_sends::*;
pub use mail_waiting::*;
pub use copy_check::{CopyFault, judge_control_copy};
pub use mailbox_age::*;
pub use mailbox_export::*;
pub use mailbox_held::*;
pub use mailbox_held_list::*;
pub use mailbox_notices::*;
pub use mailbox_enable::*;
pub use mailbox_off::*;
pub use mailbox_plane::*;
pub use mailbox_probe::*;
pub use mailbox_rcpt::*;
pub use mailbox_passwords::*;
pub use mailbox_restore::*;
pub use mailbox_restore_steps::*;
pub use mailbox_rules::{By, MailboxRefusal, OFFICIAL_NAMES};
pub use mailbox_server_names::*;
pub use mailbox_upgrade::*;
pub use mailbox_vm::*;
pub use mailboxes::*;
pub use needs::*;
pub use new_host::*;
pub use project_limit::*;
pub use projects::*;
pub use tombstones::*;
pub use quota::*;
pub use remote_delete_queue::*;
pub use repo_triggers::*;
pub use schedules::*;
pub use secrets::*;
pub use served_deployments::*;
pub use signups::*;
pub use slow_ledger::*;
pub use static_edge::{NoSuchProject, SwitchChange};
pub use slow_set::SlowSetRow;
pub use usage::*;
pub use usage_round::*;
pub use vm_slots::*;
use tables::*;
use txn::{Db, ReadTxn, WriteTxn};

#[derive(Clone)]
pub struct Store {
    db: Arc<Db>,
    /// See [`api_tokens`].
    tokens: api_tokens::Tokens,
    /// See [`crate::sign_in`].
    pub(crate) gate: Arc<crate::sign_in::Gate>,
    /// See [`Store::claim_retired`].
    claimed_slot: vm_slots::Claimed,
    /// See [`Store::cdn_use_mark`].
    cdn_mark: Arc<cdn_mark::Mark>,
    /// See [`Store::cdn_add_purge`].
    cdn_asked: Arc<cdn_purges::Asked>,
    /// See [`Store::cdn_fetch`].
    cdn_fetches: Arc<cdn_fetches::Fetches>,
    /// See [`Store::cdn_alarm`].
    cdn_alarms: Arc<cdn_alarms::Raised>,
    /// Test-only: makes the next slow-set writes fail, to prove the deploy's commit point
    /// undoes itself when the store refuses the write ([`Store::fail_slow_set_writes`]).
    #[cfg(any(test, feature = "test-support"))]
    slow_set_write_fault: Arc<std::sync::atomic::AtomicBool>,
    /// Test-only: makes an activation's commit fail ([`Store::fail_activation_commits`]).
    #[cfg(any(test, feature = "test-support"))]
    activation_commit_fault: Arc<std::sync::atomic::AtomicBool>,
    /// Test-only: makes the write of a new version fail ([`Store::fail_version_writes`]).
    #[cfg(any(test, feature = "test-support"))]
    version_write_fault: Arc<std::sync::atomic::AtomicBool>,
    /// Test-only: asked before each commit of the backup ledger or of usage rounds ([`Store::set_commit_hook`]).
    #[cfg(any(test, feature = "test-support"))]
    commit_hook: Arc<std::sync::Mutex<Option<CommitHook>>>,
}

#[cfg(any(test, feature = "test-support"))]
type CommitHook = Box<dyn Fn() -> bool + Send>;

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::start(Database::create(path).context("failed to open database")?)
    }

    fn start(db: Database) -> Result<Self> {
        let db = Db::new(db);
        let txn = db.begin_write()?;
        // Every table, so a read never meets a missing one and a snapshot copies them all.
        for def in BYTES_TABLES {
            let _ = txn.open_table(*def)?;
        }
        for def in U64_TABLES {
            let _ = txn.open_table(*def)?;
        }
        let backfilled = projects::backfill_generations(&txn)?;
        let mail_approved = Store::backfill_mail_approvals_in(&txn)?;
        let incarnations = db_incarnation::backfill(&txn)?;
        let copies_indexed = backup_catalogue::backfill_copies_by_record(&txn)?;
        let mail_disks_retired = mail_disk_copy::retire_orphans(&txn)?;
        let (owners_added, owners_dropped) = project_owners::reconcile(&txn)?;
        let tokens = api_tokens::index(&txn)?;
        txn.commit()?;
        if backfilled > 0 {
            tracing::info!(count = backfilled, "minted generations for legacy project rows");
        }
        if incarnations > 0 {
            tracing::info!(count = incarnations, "minted incarnations for existing managed DBs");
        }
        if copies_indexed > 0 {
            tracing::info!(
                count = copies_indexed,
                "indexed existing backup copies by record"
            );
        }
        if mail_disks_retired > 0 {
            tracing::info!(
                count = mail_disks_retired,
                "retired the backups of mail disks an older server deleted"
            );
        }
        if owners_added + owners_dropped > 0 {
            tracing::info!(
                added = owners_added,
                dropped = owners_dropped,
                "reconciled the projects-by-owner index"
            );
        }
        let old = tokens.count_old();
        if old > 0 {
            tracing::info!(count = old, "API tokens without a fingerprint: each gets one when next used");
        }
        if mail_approved > 0 {
            tracing::info!(
                count = mail_approved,
                "granted mail approval to projects already approved for outbound"
            );
        }

        Ok(Store {
            db: Arc::new(db),
            tokens,
            gate: Default::default(),
            claimed_slot: Default::default(),
            cdn_mark: Default::default(),
            cdn_asked: Default::default(),
            cdn_fetches: Default::default(),
            cdn_alarms: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            slow_set_write_fault: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            activation_commit_fault: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            version_write_fault: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            commit_hook: Default::default(),
        })
    }

    /// Commit a transaction of the backup ledger or of usage rounds.
    fn commit(&self, txn: WriteTxn) -> Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(go_on) = &*self.commit_hook.lock().unwrap()
            && !go_on()
        {
            anyhow::bail!("injected commit failure");
        }
        txn.commit()
    }

    /// Test-only: `hook` is asked before each commit of the backup ledger or of usage rounds from now on. False fails
    /// that one, as if the server had died just before it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_commit_hook(&self, hook: impl Fn() -> bool + Send + 'static) {
        *self.commit_hook.lock().unwrap() = Some(Box::new(hook));
    }
}

#[cfg(test)]
mod tests;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

//! Whether a control-store copy is good, for the backup keeper: what a restore onto a new machine
//! would do to it, done to a scratch view in a throwaway microVM.
//!
//! - Redb's integrity check covers every page's checksum, so a damaged row can't hide.
//! - Every table is one this version knows, and every row of each is read. The tables a server
//!   can't work without are parsed as what they hold ([`PARSED`]); the rest are the server's own
//!   caches, counters and mail logs, some of them raw bytes.
//! - The store opens, its upgrades and backfills included, and **moves to a new host by the
//!   restore's own code** ([`new_host::move_rows`]): whatever a restore decodes, now or later, a
//!   good copy has been decoded from. Only the data keys stay sealed: this has no recovery key.
//! - A store of nobody, with no project and no tenant, is nothing to restore: a new server's, or
//!   one that lost all it had. It must not become the newest good copy without a person looking.

use super::*;
use redb::{MultimapTableHandle, TableHandle};
use serde::de::{DeserializeOwned, IgnoredAny};

/// Why a copy isn't called good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyFault {
    /// The copy is at fault.
    Bad(String),
    /// This version can't judge it: a newer server's, as far as can be told.
    Unknown(String),
}

type Parses = fn(&[u8]) -> Result<()>;

fn is<T: DeserializeOwned>(row: &[u8]) -> Result<()> {
    // First that it is JSON to its end: a torn row may fail as another type before that.
    serde_json::from_slice::<IgnoredAny>(row)?;
    serde_json::from_slice::<T>(row)?;
    Ok(())
}

pub(super) const PARSED: &[(TableDefinition<&str, &[u8]>, Parses)] = &[
    (PROJECTS, is::<Project>),
    (TENANTS, is::<Tenant>),
    (API_TOKENS, is::<ApiToken>),
    (SECRETS, is::<Secret>),
    (DOMAINS, is::<DomainRecord>),
    (WILDCARD_DOMAINS, is::<DomainRecord>),
    (DEPLOYMENTS, is::<DeploymentMeta>),
    (BUILDS, is::<BuildRecord>),
    (ACCESS_KEYS, is::<AccessKey>),
    (DB_ACCESS_KEYS, is::<DbAccessKey>),
    (DB_BACKUPS, is::<DbBackup>),
    (PROJECT_DATA_KEYS, data_keys::parses),
    (BACKUP_ITEMS, is::<BackupItem>),
    (BACKUP_COPIES, is::<BackupCopy>),
    (BACKUP_NAMED, is::<NamedRow>),
    (PORT_ALLOCATIONS, is::<PortAllocation>),
    (NEEDS, is::<StoreNeed>),
    (MAILBOX_PLANE, is::<MailboxPlane>),
    (MAILBOXES, is::<Mailbox>),
    (MAILBOX_LOG, is::<MailboxChangeEntry>),
    (MAILBOX_PURGED, is::<mailbox_plane::Purged>),
    (MAIL_PERSONAL_BOUNCES, is::<mail_personal::Bounces>),
];

/// Judge the control store in `db`, which is rewritten: give it a scratch view. A damaged
/// database can panic redb.
pub fn judge_control_copy(mut db: Database) -> std::result::Result<(), CopyFault> {
    new_host::whole(&mut db).map_err(fault)?;
    if let Some(t) = unknown_table(&db).map_err(fault)? {
        return Err(CopyFault::Unknown(format!(
            "it has a table {t:?} this checker doesn't know"
        )));
    }
    let held = new_host::facts(&db).map_err(fault)?;
    if held.projects == 0 && held.tenants == 0 {
        return Err(CopyFault::Unknown(
            "it holds no project and no tenant: is it the right server's?".into(),
        ));
    }
    read_rows(&db).map_err(fault)?;
    let store = Store::start(db).map_err(fault)?;
    // As a start reads it: a list it can't read refuses the store.
    store.needs().map_err(fault)?;
    // The transaction is dropped: what matters is that it could be made.
    let move_it = || new_host::move_rows(&*store.db.begin_write()?);
    move_it()
        .context("a new host can't take it over")
        .map_err(fault)?;
    Ok(())
}

/// A whole JSON row that isn't what this version keeps there may be a newer server's, or wrong;
/// which, can't be known. Anything else is the copy's own fault.
fn fault(e: anyhow::Error) -> CopyFault {
    let shape = |e: &serde_json::Error| e.is_data();
    match e.chain().find_map(|c| c.downcast_ref()).is_some_and(shape) {
        true => CopyFault::Unknown(format!("{e:#}: perhaps a newer server's")),
        false => CopyFault::Bad(format!("{e:#}")),
    }
}

fn unknown_table(db: &Database) -> Result<Option<String>> {
    let known: std::collections::HashSet<&str> = BYTES_TABLES
        .iter()
        .map(|d| d.name())
        .chain(U64_TABLES.iter().map(|d| d.name()))
        .collect();
    let txn = db.begin_read()?;
    let one = txn.list_tables()?.find(|t| !known.contains(t.name()));
    let many = txn.list_multimap_tables()?.next();
    Ok(one
        .map(|t| t.name().to_string())
        .or(many.map(|t| t.name().to_string())))
}

fn read_rows(db: &Database) -> Result<()> {
    let txn = db.begin_read()?;
    let have: std::collections::HashSet<String> =
        txn.list_tables()?.map(|t| t.name().to_string()).collect();
    for def in BYTES_TABLES.iter().filter(|d| have.contains(d.name())) {
        let parses = PARSED.iter().find(|(d, _)| d.name() == def.name());
        for row in txn.open_table(*def)?.iter()? {
            let (_, v) = row?;
            if let Some((_, parses)) = parses {
                parses(v.value())
                    .with_context(|| format!("a row of table {:?} doesn't parse", def.name()))?;
            }
        }
    }
    for def in U64_TABLES.iter().filter(|d| have.contains(d.name())) {
        for row in txn.open_table(*def)?.iter()? {
            row?;
        }
    }
    Ok(())
}

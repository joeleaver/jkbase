//! Whether a control-store copy is good, for the backup keeper: what a restore onto a new machine
//! would do to it, done to a scratch view in a throwaway microVM.
//!
//! - Redb's integrity check covers every page's checksum, so a damaged row can't hide.
//! - Every table is one this version knows, and every row of each is read. The tables a server
//!   can't start or be restored without are parsed as what they hold; the rest are the server's
//!   own caches, counters and mail logs, some of them raw bytes.
//! - The store opens, its upgrades and backfills included.

use super::*;
use redb::TableHandle;
use serde::de::DeserializeOwned;

/// Why a copy isn't called good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyFault {
    /// The copy is at fault.
    Bad(String),
    /// A newer server's: this version can't judge it.
    Unknown(String),
}

type Parses = fn(&[u8]) -> bool;

fn is<T: DeserializeOwned>(row: &[u8]) -> bool {
    serde_json::from_slice::<T>(row).is_ok()
}

const PARSED: &[(TableDefinition<&str, &[u8]>, Parses)] = &[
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
];

/// Judge the control store in `db`, which is rewritten: give it a scratch view. A damaged
/// database can panic redb.
pub fn judge_control_copy(mut db: Database) -> std::result::Result<(), CopyFault> {
    if let Some(t) = unknown_table(&db).map_err(bad)? {
        return Err(CopyFault::Unknown(format!(
            "it has a table {t:?} this checker doesn't know"
        )));
    }
    new_host::inspect(&mut db).map_err(bad)?;
    read_rows(&db).map_err(bad)?;
    Store::start(db).map_err(bad)?;
    Ok(())
}

fn bad(e: anyhow::Error) -> CopyFault {
    CopyFault::Bad(format!("{e:#}"))
}

fn unknown_table(db: &Database) -> Result<Option<String>> {
    let known: std::collections::HashSet<&str> = BYTES_TABLES
        .iter()
        .map(|d| d.name())
        .chain(U64_TABLES.iter().map(|d| d.name()))
        .collect();
    let txn = db.begin_read()?;
    let mut tables = txn.list_tables()?;
    Ok(tables
        .find(|t| !known.contains(t.name()))
        .map(|t| t.name().to_string()))
}

fn read_rows(db: &Database) -> Result<()> {
    let txn = db.begin_read()?;
    let have: std::collections::HashSet<String> =
        txn.list_tables()?.map(|t| t.name().to_string()).collect();
    for def in BYTES_TABLES.iter().filter(|d| have.contains(d.name())) {
        let parses = PARSED.iter().find(|(d, _)| d.name() == def.name());
        for row in txn.open_table(*def)?.iter()? {
            let (_, v) = row?;
            anyhow::ensure!(
                parses.is_none_or(|(_, p)| p(v.value())),
                "a row of table {:?} doesn't parse",
                def.name()
            );
        }
    }
    for def in U64_TABLES.iter().filter(|d| have.contains(d.name())) {
        for row in txn.open_table(*def)?.iter()? {
            row?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(dir: &Path) -> std::path::PathBuf {
        let store = Store::open(&dir.join("live")).unwrap();
        let at = dir.join("copy");
        store.snapshot_to(&at).unwrap();
        stamp_snapshot(&at, 1).unwrap();
        at
    }

    fn judge(at: &Path) -> std::result::Result<(), CopyFault> {
        judge_control_copy(Database::open(at).unwrap())
    }

    #[test]
    fn a_snapshot_is_good_and_a_row_that_does_not_parse_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let at = copy(dir.path());
        assert_eq!(judge(&at), Ok(()));
        for (def, _) in PARSED {
            let put = |v: Option<&[u8]>| {
                let db = Database::open(&at).unwrap();
                let w = db.begin_write().unwrap();
                match v {
                    Some(v) => drop(w.open_table(*def).unwrap().insert("k", v).unwrap()),
                    None => drop(w.open_table(*def).unwrap().remove("k").unwrap()),
                }
                w.commit().unwrap();
            };
            put(Some(b"{\"half\":"));
            let said = format!("{:?}", judge(&at).unwrap_err());
            assert!(
                said.starts_with("Bad") && said.contains(def.name()),
                "{said}"
            );
            put(None);
        }
        assert_eq!(judge(&at), Ok(()));
    }

    #[test]
    fn a_newer_servers_store_is_not_judged() {
        let dir = tempfile::tempdir().unwrap();
        let at = copy(dir.path());
        let db = Database::open(&at).unwrap();
        let w = db.begin_write().unwrap();
        w.open_table(TableDefinition::<&str, &[u8]>::new("from_the_future"))
            .unwrap();
        w.commit().unwrap();
        drop(db);
        assert!(matches!(judge(&at), Err(CopyFault::Unknown(_))));
    }

    #[test]
    fn some_other_database_is_not_a_control_store() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("empty");
        drop(Database::create(&at).unwrap());
        assert!(matches!(judge(&at), Err(CopyFault::Bad(_))));
    }
}

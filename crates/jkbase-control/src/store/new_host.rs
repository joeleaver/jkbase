//! A control store restored from its off-host copy onto a **new machine**
//! (`jkbase-server restore-control`, docs/restore-control.md): what the copy is, and what of it
//! must not be believed there.
//!
//! - **A copy is checked before it is opened** ([`inspect_snapshot`]). [`Store::open`] makes every
//!   table it misses, so it would turn any redb file, an object store's index say, into an empty
//!   control store. One with a table this version doesn't know needs a newer server: such a table
//!   may hold rows about the lost machine, so it is neither dropped nor kept unasked (P0-NEWHOST-1).
//! - **Rows about the lost machine go** ([`Store::move_to_new_host`]): its VMs, their addresses and
//!   snapshots, its deployments' files, its local database backups. Left in, they name things a
//!   new machine doesn't have, or has under another meaning (P0-NEWHOST-1). So does each access
//!   map, which may be older and wider than the last one in force.
//! - **Nothing off-host is forgotten.** The catalogue, the delete queue, retire notes and what the
//!   files limit counts stay: they are about the provider, which still holds it all.
//! - **All of it or none**: one transaction, data keys included.

use super::snapshot::{UNKNOWN_TABLES, needs_newer, newer_table, unknown};
use super::*;
use jkbase_pace::scratch::ScratchDb;
use redb::{ReadableTableMetadata, TableHandle};
use std::collections::HashMap;

/// In a copy's [`BACKUP_STATE`] only: when it was taken.
const SNAPSHOT_TAKEN: &str = "snapshot_taken_unix";
/// Page cache for a copy that is only looked at.
const CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Tables whose every row is about the machine a copy was taken on.
pub(super) const OF_THE_OLD_HOST: &[TableDefinition<&str, &[u8]>] = &[
    // An allocation of another host is never reaped, and its address is given to nobody.
    VM_ALLOCATIONS,
    RETIRED_SLOTS,
    HOSTS,
    SNAPSHOTS,
    SERVED_DEPLOYMENTS,
    // Versions to roll back to, whose files are gone. Numbers used stay used, below.
    DEPLOYMENTS,
    DB_BACKUPS,
    DB_BACKUPS_BY_PROJECT,
    DB_RESTORES,
    // Who may read stored files: the copy may be from before a deploy that took something private
    // again. Every project must be deployed here anyway, which sets it.
    ACCESS_MAPS,
    // Sends in flight.
    BACKUP_RESERVED,
    // Of VMs that ran there.
    EARLIER_VM_DEFERRALS,
];
/// The same, of those that hold a number.
const NUMBERS_OF_THE_OLD_HOST: &[TableDefinition<&str, u64>] =
    &[EARLIER_VMS_SINCE, EARLIER_VM_TERMS];

/// Tables every control store has had since it was first copied off-host: a file without them is
/// something else.
fn required() -> [&'static str; 5] {
    [
        PROJECTS.name(),
        TENANTS.name(),
        PROJECT_DATA_KEYS.name(),
        BACKUP_ITEMS.name(),
        BACKUP_COPIES.name(),
    ]
}

/// What a control-store copy says of itself. Whoever made the copy wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotFacts {
    /// `None`: made before copies were stamped.
    pub taken_unix: Option<u64>,
    pub projects: u64,
    pub tenants: u64,
    pub data_keys: u64,
    /// Tables that whoever made it copied without knowing them; this version does.
    pub unknown_to_maker: u64,
}

/// Write into the snapshot at `path` when it was taken. A copy's upload date is the provider's
/// and says nothing of an old copy uploaded again. Not part of [`Store::snapshot_to`]: two
/// snapshots of an unchanged store are the same bytes, by which an hourly copy is skipped. Not
/// synced, as the snapshot isn't.
pub fn stamp_snapshot(path: &Path, taken_unix: u64) -> Result<()> {
    let db = Database::builder()
        .set_cache_size(CACHE_BYTES)
        .create_with_backend(ScratchDb::open(path)?)?;
    let txn = db.begin_write()?;
    txn.open_table(BACKUP_STATE)?
        .insert(SNAPSHOT_TAKEN, taken_unix)?;
    txn.commit()?;
    Ok(())
}

/// Check that the file at `path` is a whole control store this version knows every table of, and
/// say what is in it. A damaged one can panic redb: contain that.
pub fn inspect_snapshot(path: &Path) -> Result<SnapshotFacts> {
    let mut db = Database::builder()
        .set_cache_size(CACHE_BYTES)
        .open(path)
        .context("not a control store: not a database")?;
    inspect(&mut db)
}

fn inspect(db: &mut Database) -> Result<SnapshotFacts> {
    whole(db)?;
    facts(db)
}

/// Every page's checksum.
pub(super) fn whole(db: &mut Database) -> Result<()> {
    anyhow::ensure!(
        db.check_integrity().context("the database is damaged")?,
        "the database is damaged"
    );
    Ok(())
}

pub(super) fn facts(db: &Database) -> Result<SnapshotFacts> {
    let txn = db.begin_read()?;
    let have: Vec<String> = txn.list_tables()?.map(|t| t.name().to_string()).collect();
    for name in required() {
        anyhow::ensure!(
            have.iter().any(|h| h == name),
            "not a control store: it has no table {name:?}"
        );
    }
    if let Some(t) = newer_table(&txn)? {
        anyhow::bail!(needs_newer(&t));
    }
    let (taken_unix, unknown_to_maker) = match txn.open_table(BACKUP_STATE) {
        Ok(t) => {
            let number = |key| anyhow::Ok(t.get(key)?.map(|v| v.value()));
            (number(SNAPSHOT_TAKEN)?, number(UNKNOWN_TABLES)?)
        }
        Err(redb::TableError::TableDoesNotExist(_)) => (None, None),
        Err(e) => return Err(e.into()),
    };
    Ok(SnapshotFacts {
        taken_unix,
        projects: txn.open_table(PROJECTS)?.len()?,
        tenants: txn.open_table(TENANTS)?.len()?,
        data_keys: txn.open_table(PROJECT_DATA_KEYS)?.len()?,
        unknown_to_maker: unknown_to_maker.unwrap_or(0),
    })
}

/// Which project an id is in some control store, and what its data is sealed under.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registered {
    /// `None`: a row from before there were any.
    pub generation: Option<String>,
    /// The id of this generation's data key.
    pub data_key: Option<String>,
    /// That key was confirmed off-host, so something may be sealed under it (P0-KEY-1).
    pub key_used: bool,
}

/// Every project registered in the control store at `path`, by id. For a copy, or a **copy** of a
/// store that is being replaced: opening a database a crash left open repairs it in place. A
/// damaged one can panic redb.
pub fn registered_projects(path: &Path) -> Result<HashMap<String, Registered>> {
    let mut db = Database::builder().set_cache_size(CACHE_BYTES).open(path)?;
    // Half a list would pass for the projects it lacks having been deleted.
    anyhow::ensure!(db.check_integrity()?, "the database is damaged");
    let mut out = HashMap::new();
    let txn = db.begin_read()?;
    let keys = match txn.open_table(PROJECT_DATA_KEYS) {
        Ok(t) => Some(t),
        Err(redb::TableError::TableDoesNotExist(_)) => None,
        Err(e) => return Err(e.into()),
    };
    for entry in txn.open_table(PROJECTS)?.iter()? {
        let (k, v) = entry?;
        let row: Project = serde_json::from_slice(v.value())
            .with_context(|| format!("project row {:?} is corrupt", k.value()))?;
        let mut of = Registered {
            generation: row.generation,
            ..Default::default()
        };
        let key = match &keys {
            Some(t) => t.get(k.value())?,
            None => None,
        };
        if let Some(v) = key {
            let key: StoredDataKey = serde_json::from_slice(v.value())
                .with_context(|| format!("data key row {:?} is corrupt", k.value()))?;
            // Another generation's opens nothing of this one.
            if Some(&key.project_generation) == of.generation.as_ref() {
                of.key_used = key.confirmed_unix.is_some();
                of.data_key = Some(key.key_id);
            }
        }
        out.insert(k.value().to_string(), of);
    }
    Ok(out)
}

/// What [`Store::move_to_new_host`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MovedToNewHost {
    pub data_keys: usize,
    /// Projects that ran on the lost machine and must be deployed again.
    pub to_redeploy: Vec<String>,
}

fn clear<V: redb::Value + 'static>(
    txn: &redb::WriteTransaction,
    def: TableDefinition<&str, V>,
) -> Result<()> {
    txn.open_table(def)?.retain(|_, _| false)?;
    Ok(())
}

/// Rewrite the rows of `def` that `f` changes.
fn rewrite<T: serde::de::DeserializeOwned + Serialize>(
    txn: &redb::WriteTransaction,
    def: TableDefinition<&str, &[u8]>,
    mut f: impl FnMut(&str, &mut T) -> Result<bool>,
) -> Result<()> {
    let mut table = txn.open_table(def)?;
    let mut changed = Vec::new();
    for entry in table.iter()? {
        let (k, v) = entry?;
        let mut row: T = serde_json::from_slice(v.value())
            .with_context(|| format!("{} row {:?} is corrupt", def.name(), k.value()))?;
        if f(k.value(), &mut row)? {
            changed.push((k.value().to_string(), serde_json::to_vec(&row)?));
        }
    }
    for (k, v) in changed {
        table.insert(k.as_str(), v.as_slice())?;
    }
    Ok(())
}

/// Every version number a project ever used stays used: its history goes, and rows from before the
/// high-water mark existed have only that and `current_version` to say so.
fn keep_version_numbers(txn: &redb::WriteTransaction) -> Result<()> {
    let mut used: HashMap<String, u64> = HashMap::new();
    let mut saw = |id: &str, v: u64| {
        let max = used.entry(id.to_string()).or_default();
        *max = v.max(*max);
    };
    for entry in txn.open_table(DEPLOYMENTS)?.iter()? {
        let row: DeploymentMeta = serde_json::from_slice(entry?.1.value())?;
        saw(&row.project_id, row.version);
    }
    for entry in txn.open_table(PROJECTS)?.iter()? {
        let (k, v) = entry?;
        let row: Project = serde_json::from_slice(v.value())?;
        saw(k.value(), row.current_version.unwrap_or(0));
    }
    let mut marks = txn.open_table(DEPLOY_VERSION_HWM)?;
    for (id, v) in used {
        let had = marks.get(id.as_str())?.map_or(0, |m| m.value());
        if v > had {
            marks.insert(id.as_str(), v)?;
        }
    }
    Ok(())
}

/// All of a move but the data keys, whose rows need the recovery key. The keeper's check
/// (`copy_check`) runs it too, so a table that is decoded here from now on is one a good copy has
/// been decoded from.
pub(super) fn move_rows(txn: &redb::WriteTransaction) -> Result<Vec<String>> {
    // Whoever calls this without having inspected the store.
    if let Some(t) = unknown(txn.list_tables()?) {
        anyhow::bail!(needs_newer(&t));
    }
    let mut to_redeploy = Vec::new();
    keep_version_numbers(txn)?;
    for def in OF_THE_OLD_HOST {
        clear(txn, *def)?;
    }
    for def in NUMBERS_OF_THE_OLD_HOST {
        clear(txn, *def)?;
    }
    let mut projects = Vec::new();
    rewrite(txn, PROJECTS, |id, p: &mut Project| {
        anyhow::ensure!(p.id == id, "project row {id:?} is of {:?}", p.id);
        // It becomes a directory name.
        anyhow::ensure!(
            crate::api::git::is_valid_project_id(id),
            "project {id:?} is no project id"
        );
        projects.push(p.clone());
        let ran = matches!(p.state, ProjectState::Active | ProjectState::Hibernated)
            && p.current_version.is_some();
        if ran {
            p.state = ProjectState::NeedsRedeploy;
        }
        if p.state == ProjectState::NeedsRedeploy {
            to_redeploy.push(p.id.clone());
        }
        Ok(p.vm_ip.take().is_some() || ran)
    })?;
    for p in &projects {
        backup_ledger::retire_named_in(txn, p)?;
    }
    rewrite(txn, BUILDS, |_, b: &mut BuildRecord| {
        let over = |p| matches!(p, BuildPhase::Succeeded | BuildPhase::Failed);
        if over(b.phase) {
            return Ok(false);
        }
        b.phase = BuildPhase::Failed;
        b.error = Some("the server was lost during this build; deploy again".into());
        for t in b.targets.iter_mut().filter(|t| !over(t.phase)) {
            t.phase = BuildPhase::Failed;
        }
        Ok(true)
    })?;
    // Empty: this host, whatever it is called. The public port numbers are tenants' to keep.
    rewrite(txn, PORT_ALLOCATIONS, |_, a: &mut PortAllocation| {
        Ok(!std::mem::take(&mut a.host_id).is_empty())
    })?;
    rewrite(txn, BACKUP_ITEMS, |_, i: &mut BackupItem| {
        Ok(std::mem::take(&mut i.noted))
    })?;
    // What was purged since the copy was made is not on record in it.
    cdn_purges::everything_in(txn)?;
    // Nor what became of the zones. The mark beside the database shows that too, unless the
    // machine had none.
    cdn_mark::hold_in(txn, auth::timestamp())?;
    clear(txn, DB_INCARNATIONS)?;
    db_incarnation::backfill(txn)?;
    let mut state = txn.open_table(BACKUP_STATE)?;
    state.remove(SNAPSHOT_TAKEN)?;
    state.remove(UNKNOWN_TABLES)?;
    state.remove(control_copy::CONTROL_STORE_SENT)?;
    txn.open_table(KEEPER_STATE)?
        .remove(control_copy::CONTROL_STORE_VERSION)?;
    Ok(to_redeploy)
}

impl Store {
    /// Make this restored copy the store of a new machine, in one transaction: wrap every data
    /// key again under its host key, and drop or reset what was true only of the lost one.
    /// `host` is asked for the key once every data key has opened with `recovery`, so a copy
    /// that fails makes none.
    ///
    /// - Projects that ran need a deploy: their built files are gone. Names, domains, secrets,
    ///   public ports and version numbers are kept.
    /// - Builds under way failed with the machine.
    /// - **A managed database gets a new incarnation.** The one a redeploy makes is empty; as the
    ///   old one, its copies would become the newest good ones and those holding the data expire.
    /// - What each project had off-host counts from now, until its lock has run out: the index that
    ///   named it is gone (P0-LED).
    /// - A backup item [`BackupItem::noted`] no longer is: its first copy may be younger than this
    ///   store, and a delete without a retire note would leave that off-host for ever.
    /// - The next control-store copy is due at once.
    pub fn move_to_new_host(
        &self,
        recovery: &jkbase_seal::Identity,
        host: impl FnOnce() -> Result<jkbase_seal::HostKey>,
    ) -> Result<MovedToNewHost> {
        let txn = self.db.begin_write()?;
        let data_keys = data_keys::rewrap_in(&txn, recovery, host)?;
        let to_redeploy = move_rows(&txn)?;
        txn.commit()?;
        Ok(MovedToNewHost {
            data_keys,
            to_redeploy,
        })
    }
}

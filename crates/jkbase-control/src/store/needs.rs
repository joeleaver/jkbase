//! The store's list of needs (docs/managed-mailboxes-design.md §3.1; the why is in
//! [`jkbase_common::needs`]) and its plain-file mirror, which `tools/start-check.sh` reads before
//! each start of the server and the mail edge.
//!
//! **The file is never behind the store:** a new need reaches the file first, inside the write
//! transaction that then commits it, so two adds can't write over each other either. A crash
//! between the two leaves one need too many in the file, which refuses a build it needn't until
//! the next start writes the file again.

use super::*;
use jkbase_common::needs::{Need, needs_text, valid_name};
use std::io::Write;

/// The file's name in the server's data directory.
pub const NEEDS_FILE: &str = "needs";

/// One need. The services are plain names, so a build carries along those it doesn't know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreNeed {
    pub name: String,
    pub services: Vec<String>,
    pub added_unix: u64,
}

impl StoreNeed {
    /// What the check can parse; anything else in the file would refuse every start.
    fn writable(&self) -> bool {
        valid_name(&self.name)
            && !self.services.is_empty()
            && self
                .services
                .iter()
                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase()))
    }
}

fn read_in(t: &impl ReadableTable<&'static str, &'static [u8]>) -> Result<Vec<StoreNeed>> {
    let mut out = Vec::new();
    for e in t.iter()? {
        let (k, v) = e?;
        let n: StoreNeed = serde_json::from_slice(v.value())
            .with_context(|| format!("the store's need {:?} can't be read", k.value()))?;
        anyhow::ensure!(
            n.name == k.value() && n.writable(),
            "the store's need {:?} is malformed",
            k.value()
        );
        out.push(n);
    }
    Ok(out)
}

/// Make `file` say exactly `needs`: temporary file, sync, rename, sync of the directory. A file
/// that says it already is left alone, so a full disk doesn't stop an ordinary start.
fn write_file(file: &Path, needs: &[StoreNeed]) -> Result<()> {
    let text = needs_text(needs.iter().map(|n| (n.name.as_str(), &n.services[..])));
    if std::fs::read(file).is_ok_and(|cur| cur == text.as_bytes()) {
        return Ok(());
    }
    let dir = file.parent().context("the needs file has no directory")?;
    let tmp = file.with_extension("tmp");
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, file)?;
        std::fs::File::open(dir)?.sync_all()
    };
    write().with_context(|| format!("writing {}", file.display()))
}

impl Store {
    pub fn needs(&self) -> Result<Vec<StoreNeed>> {
        read_in(&self.db.begin_read()?.open_table(NEEDS)?)
    }

    /// Record that this store now needs `need`: call it before writing the first row that depends
    /// on it, and write no such row if this fails. Repeating it is cheap. A need already there
    /// keeps every service it bound.
    pub fn add_need(&self, file: &Path, need: &Need, now: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut t = txn.open_table(NEEDS)?;
            let mut row = match t.get(need.name)? {
                Some(v) => serde_json::from_slice(v.value())?,
                None => StoreNeed {
                    name: need.name.into(),
                    services: Vec::new(),
                    added_unix: now,
                },
            };
            for s in need.services {
                if !row.services.iter().any(|have| have == s) {
                    row.services.push(s.to_string());
                }
            }
            anyhow::ensure!(row.writable(), "the need {:?} can't be written", need.name);
            t.insert(need.name, serde_json::to_vec(&row)?.as_slice())?;
            write_file(file, &read_in(&t)?)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Write `file` again from the store, as every server start does. Returns the needs.
    pub fn write_needs_file(&self, file: &Path) -> Result<Vec<StoreNeed>> {
        // A write transaction, never committed: it keeps an add from running meanwhile.
        let txn = self.db.begin_write()?;
        let needs = read_in(&txn.open_table(NEEDS)?)?;
        write_file(file, &needs)?;
        Ok(needs)
    }
}

/// Write `file` again from the store at `db`, with the server stopped: the way out when the file is
/// damaged and so refuses the start that would repair it. Reads the one table and runs none of
/// [`Store::open`]'s upgrades, so any build that has this may be used.
pub fn write_needs_file_offline(db: &Path, file: &Path) -> Result<Vec<StoreNeed>> {
    let db = Database::open(db).context("opening the control store (is the server stopped?)")?;
    let txn = db.begin_read()?;
    let needs = match txn.open_table(NEEDS) {
        Ok(t) => read_in(&t)?,
        Err(redb::TableError::TableDoesNotExist(_)) => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    write_file(file, &needs)?;
    Ok(needs)
}

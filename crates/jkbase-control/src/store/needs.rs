//! The store's list of needs (docs/managed-mailboxes-design.md §3.1; the why is in
//! [`jkbase_common::needs`]) and its plain-file mirror, which `tools/start-check.sh` reads before
//! each start of the server and the mail edge.
//!
//! **The file is never behind the store:** a new need reaches the file first, inside the write
//! transaction that then commits it, so two adds can't write over each other either. A crash
//! between the two leaves one need too many in the file, which refuses a build it needn't until
//! the next start writes the file again.

use super::txn::ReadTxn;
use super::*;
use jkbase_common::needs::{
    MAILBOXES as MAILBOXES_NEED, NEEDS_HEADER, Need, needs_text, valid_name,
};
use redb::ReadableTableMetadata;
use std::io::Write;
use std::path::PathBuf;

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

/// Make `file` say exactly `needs`.
fn write_file(file: &Path, needs: &[StoreNeed]) -> Result<()> {
    let text = needs_text(needs.iter().map(|n| (n.name.as_str(), &n.services[..])));
    write_bytes(file, text.as_bytes())
}

/// Temporary file, sync, rename, sync of the directory. A file that says it already isn't written,
/// so a full disk doesn't stop an ordinary start; but its name may be from a try that failed at
/// the last step, so the directory is synced even so.
pub(super) fn write_bytes(file: &Path, bytes: &[u8]) -> Result<()> {
    let dir = file.parent().context("the file has no directory")?;
    let tmp = file.with_extension("tmp");
    let write = || -> std::io::Result<()> {
        if !std::fs::read(file).is_ok_and(|cur| cur == bytes) {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            std::fs::rename(&tmp, file)?;
        }
        std::fs::File::open(dir)?.sync_all()
    };
    write().with_context(|| format!("writing {}", file.display()))
}

/// What a needs file says; `None` if it isn't whole. It must read whatever the check does.
fn parse(text: &str) -> Option<Vec<StoreNeed>> {
    let lines: Vec<&str> = text.strip_suffix('\n')?.split('\n').collect();
    let [NEEDS_HEADER, rows @ .., end] = lines.as_slice() else {
        return None;
    };
    let rows = rows.iter().map(|l| {
        let (name, services) = l.split_once(' ')?;
        let need = StoreNeed {
            name: name.into(),
            services: services.split(',').map(Into::into).collect(),
            added_unix: 0,
        };
        need.writable().then_some(need)
    });
    let rows = rows.collect::<Option<Vec<_>>>()?;
    (*end == format!("end {}", rows.len())).then_some(rows)
}

/// The needs file while another store takes the live one's place (`restore-control`): at every
/// moment it says at least what the store then live needs, whichever that is.
#[derive(Debug)]
pub struct NeedsSwap {
    file: PathBuf,
    /// Absent if `None`.
    was: Option<Vec<u8>>,
}

impl NeedsSwap {
    pub fn begin(file: PathBuf) -> Result<Self> {
        let was = match std::fs::read(&file) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
        };
        Ok(Self { file, was })
    }

    /// Before the swap: what the file said, and `new` too. One that can't be read stays, as it
    /// refuses every start.
    pub fn both(&self, new: &[StoreNeed]) -> Result<()> {
        let mut all = match &self.was {
            None => Vec::new(),
            Some(b) => match std::str::from_utf8(b).ok().and_then(parse) {
                Some(needs) => needs,
                None => return Ok(()),
            },
        };
        for n in new {
            match all.iter_mut().find(|have| have.name == n.name) {
                Some(have) => {
                    for s in &n.services {
                        if !have.services.contains(s) {
                            have.services.push(s.clone());
                        }
                    }
                }
                None => all.push(n.clone()),
            }
        }
        write_file(&self.file, &all)
    }

    /// The new store is live.
    pub fn done(&self, new: &[StoreNeed]) -> Result<()> {
        write_file(&self.file, new)
    }

    /// The old one stays.
    pub fn undo(&self) -> Result<()> {
        match &self.was {
            Some(b) => write_bytes(&self.file, b),
            None => match std::fs::remove_file(&self.file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(e).with_context(|| format!("removing {}", self.file.display()))
                }
                _ => Ok(()),
            },
        }
    }
}

impl Store {
    pub fn needs(&self) -> Result<Vec<StoreNeed>> {
        read_in(&self.db.begin_read()?.open_table(NEEDS)?)
    }

    pub(super) fn needs_in(txn: &impl ReadTxn, need: &Need) -> Result<bool> {
        Ok(txn.read_table(NEEDS)?.get(need.name)?.is_some())
    }

    pub fn has_need(&self, need: &Need) -> Result<bool> {
        Self::needs_in(&self.db.begin_read()?, need)
    }

    /// Whether any project has mailboxes, by any row, a deleted project's or an unreadable one
    /// too; or any ever had one that could get mail.
    pub fn knows_mailboxes(&self) -> Result<bool> {
        let txn = self.db.begin_read()?;
        Ok(Self::needs_in(&txn, &MAILBOXES_NEED)? || !txn.open_table(MAILBOX_PLANE)?.is_empty()?)
    }

    /// Record that this store now needs `need`: call it before writing the first row that depends
    /// on it, and write no such row if this fails. Repeating it is cheap. A need already there
    /// keeps every service it bound.
    pub fn add_need(&self, file: &Path, need: &Need, now: u64) -> Result<()> {
        let txn = self.db.begin_write()?;
        Self::add_need_in(&txn, file, need, now)?;
        txn.commit()?;
        Ok(())
    }

    /// [`Self::add_need`] in the transaction that writes the first row depending on it.
    pub(super) fn add_need_in(
        txn: &redb::WriteTransaction,
        file: &Path,
        need: &Need,
        now: u64,
    ) -> Result<()> {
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

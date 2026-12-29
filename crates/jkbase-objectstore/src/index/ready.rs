//! Leaving an index in a state its next open needn't repair, and what a repair took.
//!
//! redb rebuilds which pages are in use by reading the whole file, unless the last commit left
//! that beside the data (`set_quick_repair`) or the database was closed. A planned restart closes
//! nothing: it ends in `exit(0)` on purpose. So from its begin on every commit to an index leaves
//! it ([`exit_is_near`]), and each open one gets such a commit ([`Index::make_ready`]). Not
//! before: it makes commits several times slower.

use super::{Index, ObjectError, Result, db_builder};
use redb::{Database, WriteTransaction};
use std::cell::OnceCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Instant;
use tracing::{info, warn};

/// Never unset: the process is about to end.
static EXIT_IS_NEAR: AtomicBool = AtomicBool::new(false);

/// From here on every write to an index leaves it ready.
pub(crate) fn exit_is_near() {
    EXIT_IS_NEAR.store(true, SeqCst);
}

/// Begin a write to a live index, and whether its commit leaves the index ready.
///
/// Looked up with redb's one writer lock held. So a write that began before [`exit_is_near`], and
/// whose commit undoes what others left, commits before any that begins after it: once one commit
/// left the index ready, every later one does.
pub(super) fn begin_write(db: &Database) -> Result<(WriteTransaction, bool)> {
    let mut w = db.begin_write()?;
    let ready = EXIT_IS_NEAR.load(SeqCst);
    w.set_quick_repair(ready);
    Ok((w, ready))
}

impl Index {
    /// Whether the last commit left the index ready, as then every later one will.
    pub fn is_ready(&self) -> bool {
        self.ready.load(SeqCst)
    }

    /// Once [`exit_is_near`]: an empty write, which leaves the index ready. A process killed in
    /// the midst of it leaves the commit before, to be repaired as ever.
    pub fn make_ready(&self) -> Result<()> {
        self.write(|_| Ok(()))
    }
}

/// Whether an open had to repair the file, and since when it did.
#[derive(Default)]
pub(super) struct RepairWatch(Rc<OnceCell<Instant>>);

impl RepairWatch {
    /// redb calls back before it reads the first page for a repair, whatever the file's size, then
    /// after each of its passes; and never if it needs no repair.
    pub fn builder(&self) -> redb::Builder {
        let mut b = db_builder();
        let began = self.0.clone();
        b.set_repair_callback(move |_| {
            began.get_or_init(Instant::now);
        });
        b
    }

    /// One line if there was a repair, whether it worked out or not. A store's root is named after
    /// its project.
    pub fn log(&self, path: &Path, failed: Option<&ObjectError>) {
        let Some(began) = self.0.get() else { return };
        let took_ms = began.elapsed().as_millis() as u64;
        let root = path.parent().and_then(Path::file_name);
        let project = root.unwrap_or_default().to_string_lossy();
        let bytes = std::fs::metadata(path).map_or(0, |m| m.len());
        match failed {
            None => info!(%project, bytes, took_ms, "storage index repaired: it was not closed"),
            Some(error) => {
                warn!(%project, bytes, took_ms, %error, "storage index could not be repaired")
            }
        }
    }

    #[cfg(test)]
    pub fn repaired(&self) -> bool {
        self.0.get().is_some()
    }
}

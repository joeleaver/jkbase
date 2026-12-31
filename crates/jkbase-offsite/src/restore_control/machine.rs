//! The machine a run restores to: its data dir, locked, and what the run has done there so far.
//! However the run ends, this takes back what it can and says how things stand.

use super::super::restore::install::{check_server_user, remove_tree, sync_dir};
use super::super::restore::interrupt::Interrupt;
use super::ending::{Ending, Failed, Live};
use super::{Report, STAGING, disk, hold, install};
use anyhow::{Context, Result, anyhow, ensure};
use futures_util::FutureExt;
use jkbase_control::store::NeedsSwap;
use std::fs::File;
use std::os::unix::fs::DirBuilderExt;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

pub(crate) struct Machine<'a> {
    pub(super) data: &'a Path,
    pub(super) interrupt: &'a Interrupt,
    /// The store to replace, locked.
    pub(super) old: Option<install::Existing>,
    /// Recorded at the very step that changes it.
    pub(super) live: Live,
    pub(super) placing: disk::Placing,
    /// The old store's second name.
    pub(super) kept: Option<PathBuf>,
    pub(super) needs: Option<NeedsSwap>,
}

/// Do `work` on the machine with data dir `data`, no other run beside it.
pub(crate) async fn run_on<'a>(
    data: &'a Path,
    replace: bool,
    interrupt: &'a Interrupt,
    work: impl AsyncFnOnce(&mut Machine<'a>) -> Result<Report>,
) -> Result<Report, Failed> {
    let dir = File::open(data).with_context(|| format!("data dir {}", data.display()))?;
    check_server_user(data)?;
    let _alone = install::lock(dir, "another restore-control is running on this data dir")?;
    let mut m = Machine {
        data,
        interrupt,
        old: None,
        live: install::there(data)?,
        placing: disk::Placing::default(),
        kept: None,
        needs: None,
    };
    let done = match m.prepare(replace) {
        Ok(()) => AssertUnwindSafe(work(&mut m))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| {
                Err(anyhow!(
                    "it panicked, as a database that is damaged or forged makes its reader do"
                ))
            }),
        Err(e) => Err(e),
    };
    let done = m.end(done);
    interrupt.idle(match &done {
        // Until the report is out.
        Ok(_) => Ending::look(data, Live::Restored, Vec::new()).to_string(),
        Err(e) => e.ending.clone(),
    });
    done
}

impl Machine<'_> {
    pub(super) fn staging(&self) -> PathBuf {
        self.data.join(STAGING)
    }

    pub(super) fn objectstore(&self) -> PathBuf {
        self.data.join("objectstore")
    }

    fn prepare(&mut self, replace: bool) -> Result<()> {
        // First of all: a crashed run's holds every secret of the platform.
        remove_tree(&self.staging())?;
        self.old = install::existing(self.data, replace)?;
        let objectstore = self.objectstore();
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&objectstore)
            .with_context(|| format!("creating {}", objectstore.display()))?;
        sync_dir(self.data)?;
        // Before anything that can fail for a reason of its own: whatever does, a server started
        // here then deletes nothing from the slow tier.
        self.interrupt.staging_after(
            &self.staging(),
            || hold::raise(&objectstore),
            || Ending::look(self.data, self.live, Vec::new()).to_string(),
        )?;
        ensure!(
            disk::one_filesystem(self.data, &objectstore)?,
            "{} is on another filesystem than {} (mounted there, or a symbolic link). This and \
             restore-files put things in place by renames, which can't cross filesystems. Put both \
             on one, for instance by mounting the larger at {1}, and move there what is in either",
            objectstore.display(),
            self.data.display()
        );
        Ok(())
    }

    fn end(mut self, done: Result<Report>) -> Result<Report, Failed> {
        let mut problems = Vec::new();
        // Once the restored store is live, what was moved belongs with it.
        if done.is_err() && self.live != Live::Restored {
            if let Err(e) = self.placing.undo() {
                problems.push(format!("{e:#}"));
            }
            if let Some(Err(e)) = self.needs.take().map(|n| n.undo()) {
                problems.push(format!("{e:#}"));
            }
            if let Some(kept) = self.kept.take()
                && let Err(e) = install::unkeep(self.data, &kept)
            {
                problems.push(format!("{} is left: {e:#}", kept.display()));
            }
        }
        let cleaned = remove_tree(&self.staging());
        let cause = match (done, cleaned) {
            (Ok(r), Ok(())) => return Ok(r),
            (Ok(_), Err(e)) | (Err(e), _) => e,
        };
        Err(Failed {
            cause,
            ending: Ending::look(self.data, self.live, problems).to_string(),
        })
    }
}

//! One round of the disk lane, for an on-box test that can't wait a [`TICK`](super::TICK) for the job's next and
//! wants its word: as the job goes through one, on the real store, provider and devices, but it stops where it
//! would freeze a disk. So a disk that is due and may be copied is `Skipped(Stopping)`, and nothing was done to it.

use super::disk_copy::{Devices, Disk, Frozen, NotFrozen, Stamp, Whose};
use super::disk_round::{DiskLane, DiskState, Size};
use super::worker::Worker;
use super::{FilesSource, config};
use anyhow::Result;
use futures_util::future::BoxFuture;
use jkbase_control::store::{MailboxPlane, Store};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

struct UpToTheFreeze(Arc<dyn Devices>);

impl Devices for UpToTheFreeze {
    fn disk<'a>(&'a self, pid: &'a str) -> BoxFuture<'a, Result<Option<Disk>>> {
        self.0.disk(pid)
    }

    fn being_restored<'a>(&'a self, plane: &'a MailboxPlane) -> BoxFuture<'a, Result<bool>> {
        self.0.being_restored(plane)
    }

    fn unchanged<'a>(&'a self, pid: &'a str, stamp: Stamp) -> BoxFuture<'a, Result<bool>> {
        self.0.unchanged(pid, stamp)
    }

    fn occupied(&self) -> BoxFuture<'_, Result<Option<String>>> {
        self.0.occupied()
    }

    fn freeze<'a>(&'a self, _pid: &'a str) -> BoxFuture<'a, Result<Frozen, NotFrozen>> {
        Box::pin(async { Err(NotFrozen::Stopping) })
    }

    fn memory_snapshot(&self, pid: &str) -> Option<Whose> {
        self.0.memory_snapshot(pid)
    }
}

/// What the round did, in the words of its report: `in_the_way` is whose copy's devices are there, the running
/// job's too. `config` needs a `work_dir` of its own, as loading one sweeps that. Blocks, and not on a runtime's
/// thread.
pub(crate) fn run(
    config: &Path,
    domain: &str,
    store: &Store,
    devices: Arc<dyn Devices>,
) -> Result<Value> {
    let worker = Worker::new(
        config::load(config, domain)?,
        store.clone(),
        FilesSource::default(),
    );
    let devices: Arc<dyn Devices> = Arc::new(UpToTheFreeze(devices));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (state, mut lane) = (DiskState::default(), DiskLane::new(Size::Small));
    let report = rt.block_on(worker.disks_round(&devices, &state, &mut lane))?;
    let done = report.done.iter();
    let done: Vec<_> = done.map(|(vm, o)| json!([vm, format!("{o:?}")])).collect();
    Ok(json!({"done": done, "failed": report.failed, "in_the_way": report.in_the_way}))
}

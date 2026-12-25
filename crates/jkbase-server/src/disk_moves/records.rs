//! Where the records say that a VM's disk is: its holder, which the next attach reads, and the handoff
//! record, by which the next server finds the VM.

use super::Records;
use crate::handoff;
use anyhow::{Context, Result};
use jkbase_substrate::{DataDiskProvider, FenceToken};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The records of one running VM, for a blocking thread.
pub(crate) struct DiskRecords {
    pub disks: Arc<dyn DataDiskProvider>,
    pub token: FenceToken,
    pub runtime_dir: PathBuf,
    pub id: String,
    pub runtime: tokio::runtime::Handle,
}

impl Records for DiskRecords {
    /// If the second fails, the first names a loop the VM isn't on. That is a hint only: an attach goes
    /// by what the kernel has bound to the image.
    fn name(&self, dev: &Path) -> Result<()> {
        self.runtime
            .block_on(self.disks.set_writer_loop(&self.id, &self.token, dev))
            .context("the disk's holder")?;
        name_in_handoff(&self.runtime_dir, &self.id, dev)
    }
}

/// Without a record there is nothing to change, and the VM isn't to be moved: it is being stopped.
pub(crate) fn name_in_handoff(runtime_dir: &Path, id: &str, dev: &Path) -> Result<()> {
    let mut rec = handoff::read_strict(runtime_dir, id).context("no handoff record")?;
    rec.loop_dev = Some(dev.to_string_lossy().into_owned());
    handoff::write(runtime_dir, id, &rec).context("the handoff record")
}

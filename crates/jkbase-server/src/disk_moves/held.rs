//! What this server holds open for a VM in a jail, whose node names a device by number: a move holds
//! the next device before the node names it, and lets go of the last once nothing does. For any other
//! VM nothing is held, and all of this does nothing.

use anyhow::Result;
use jkbase_substrate::disk_copy::Copies;
use std::path::Path;

/// All of these block.
pub(crate) trait Held {
    /// [`Copies::pin_also`].
    fn also(&self, dev: &Path) -> Result<()>;
    /// [`Copies::pin_only`].
    fn only(&self, dev: &Path) -> Result<()>;
}

/// Of the disk `id`.
pub(crate) struct Pinned {
    pub copies: Copies,
    pub id: String,
}

impl Held for Pinned {
    fn also(&self, dev: &Path) -> Result<()> {
        Ok(self.copies.pin_also(&self.id, dev)?)
    }

    fn only(&self, dev: &Path) -> Result<()> {
        Ok(self.copies.pin_only(&self.id, dev)?)
    }
}

/// A VM that isn't jailed, whose disks aren't at hand.
#[cfg(test)]
pub(crate) struct NotHeld;

#[cfg(test)]
impl Held for NotHeld {
    fn also(&self, _: &Path) -> Result<()> {
        Ok(())
    }

    fn only(&self, _: &Path) -> Result<()> {
        Ok(())
    }
}

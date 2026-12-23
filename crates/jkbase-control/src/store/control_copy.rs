//! The control store's own off-host copy. It has no row in the catalogue, only when one was last sent
//! and which version that is: the keeper's reports are held against it ([`NewestControl`]).

use super::*;

pub(super) const CONTROL_STORE_SENT: &str = "control_store_sent_unix";
/// In [`KEEPER_STATE`]: the version the reports are held against.
pub(super) const CONTROL_STORE_VERSION: &str = "control_store_version";

impl Store {
    /// When a control-store copy last reached every off-host copy, if ever.
    pub fn control_store_sent_unix(&self) -> Result<Option<u64>> {
        let txn = self.db.begin_read()?;
        Ok(txn
            .open_table(BACKUP_STATE)?
            .get(CONTROL_STORE_SENT)?
            .map(|v| v.value()))
    }

    /// The version of that copy; `None` also if it was sent before this was kept.
    pub fn control_store_version(&self) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let row = txn.open_table(KEEPER_STATE)?.get(CONTROL_STORE_VERSION)?;
        let version = row.map(|v| String::from_utf8(v.value().to_vec()));
        Ok(version.transpose()?)
    }

    pub fn record_control_store_sent(&self, unix: u64, version: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(BACKUP_STATE)?
            .insert(CONTROL_STORE_SENT, unix)?;
        txn.open_table(KEEPER_STATE)?
            .insert(CONTROL_STORE_VERSION, version.as_bytes())?;
        txn.commit()?;
        Ok(())
    }

    /// Whether the control-store copy sent last is gone, or may be: a new one is due then, and once
    /// that is sent this is over.
    pub fn control_copy_missing(&self) -> Result<bool> {
        let newest = self.keeper_state()?.control_newest;
        let missing = newest.filter(|n| n.absent.is_some()).map(|n| n.version_id);
        Ok(missing.is_some() && missing == self.control_store_version()?)
    }
}

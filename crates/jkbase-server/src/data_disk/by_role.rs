//! The data disks of the mail VMs in a directory of their own ([`jkbase_common::vm_paths`]), behind
//! the one [`DataDiskProvider`] everybody already uses: the id says which directory.

use crate::vm_identity::{VmRole, split_vm_id};
use async_trait::async_trait;
use jkbase_common::vm_paths;
use jkbase_substrate::{
    Backend, BlockDevice, Caps, DataDiskProvider, Ensured, FenceToken, LocalLoop, Result,
};
use std::path::Path;

pub(crate) struct DisksByRole {
    tenant: LocalLoop,
    mail: LocalLoop,
}

impl DisksByRole {
    pub(crate) fn open(data_dir: &Path) -> Result<Self> {
        Ok(Self {
            tenant: LocalLoop::open(vm_paths::data_disks(data_dir, VmRole::App))?,
            mail: LocalLoop::open(vm_paths::data_disks(data_dir, VmRole::Mail))?.keeping_pins(),
        })
    }

    fn of(&self, id: &str) -> &LocalLoop {
        match split_vm_id(id).1 {
            VmRole::App | VmRole::Db => &self.tenant,
            VmRole::Mail => &self.mail,
        }
    }
}

impl Backend for DisksByRole {
    fn backend_name(&self) -> &str {
        self.tenant.backend_name()
    }
    fn caps(&self) -> Caps {
        self.tenant.caps()
    }
}

/// Every method, those with a default too: the default would quietly drop the call.
#[async_trait]
impl DataDiskProvider for DisksByRole {
    async fn ensure(&self, id: &str, size_bytes: u64) -> Result<Ensured> {
        self.of(id).ensure(id, size_bytes).await
    }
    async fn exists(&self, id: &str) -> Result<bool> {
        self.of(id).exists(id).await
    }
    async fn attach_rwo(&self, id: &str, token: &FenceToken) -> Result<BlockDevice> {
        self.of(id).attach_rwo(id, token).await
    }
    async fn set_writer_pid(&self, id: &str, token: &FenceToken, pid: u32) -> Result<()> {
        self.of(id).set_writer_pid(id, token, pid).await
    }
    async fn adopt_writer(
        &self,
        id: &str,
        token: &FenceToken,
        loop_dev: &str,
        fc_pid: u32,
        fc_starttime: u64,
    ) -> Result<()> {
        self.of(id)
            .adopt_writer(id, token, loop_dev, fc_pid, fc_starttime)
            .await
    }
    async fn close_pin(&self, id: &str) -> Result<()> {
        self.of(id).close_pin(id).await
    }
    async fn detach(&self, id: &str) -> Result<()> {
        self.of(id).detach(id).await
    }
    async fn destroy(&self, id: &str) -> Result<()> {
        self.of(id).destroy(id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mail disks alone stay pinned. An id no disk can have is refused by both, not passed over.
    #[tokio::test]
    async fn a_pins_end_is_passed_on() {
        let dir = tempfile::tempdir().unwrap();
        let disks = DisksByRole::open(dir.path()).unwrap();
        assert!(disks.of("shop.mail").keeps_pins());
        assert!(!disks.of("shop").keeps_pins());
        assert!(disks.close_pin("../shop.mail").await.is_err());
        disks.close_pin("shop.mail").await.unwrap();
    }

    #[tokio::test]
    async fn a_mail_disk_is_only_ever_under_mail() {
        let dir = tempfile::tempdir().unwrap();
        let disks = DisksByRole::open(dir.path()).unwrap();
        let put = |rel: &str| std::fs::write(dir.path().join(rel), b"x").unwrap();

        put("data-disks/shop.mail.img");
        assert!(!disks.exists("shop.mail").await.unwrap());
        put("mail/data-disks/shop.mail.img");
        assert!(disks.exists("shop.mail").await.unwrap());

        for id in ["shop", "shop.db"] {
            put(&format!("mail/data-disks/{id}.img"));
            assert!(!disks.exists(id).await.unwrap(), "{id}");
            put(&format!("data-disks/{id}.img"));
            assert!(disks.exists(id).await.unwrap(), "{id}");
        }
    }
}

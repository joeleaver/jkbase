//! The data disks of the mail VMs in a directory of their own ([`jkbase_common::vm_paths`]), behind
//! the one [`DataDiskProvider`] everybody already uses: the id says which directory.

use crate::vm_identity::{VmRole, split_vm_id};
use async_trait::async_trait;
use jkbase_common::vm_paths;
use jkbase_substrate::disk_copy::Copies;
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
    /// Of the tenants' disks alone: a running mail VM can't be moved to a copy's live device, which
    /// isn't in its jail. Asked for a mail disk, they say that there is no copy, and make none.
    fn copies(&self) -> Option<&Copies> {
        self.tenant.copies()
    }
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
    async fn set_writer_loop(&self, id: &str, token: &FenceToken, dev: &Path) -> Result<()> {
        self.of(id).set_writer_loop(id, token, dev).await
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

    /// Every call goes to the id's own directory, and none is dropped.
    #[tokio::test]
    async fn a_moved_writers_loop_is_recorded_with_its_own_disk() {
        let dir = tempfile::tempdir().unwrap();
        let disks = DisksByRole::open(dir.path()).unwrap();
        let token = |id: &str| FenceToken {
            scope: id.into(),
            epoch: 3,
            holder: "h".into(),
            source_id: "h".into(),
        };
        for (id, at) in [("shop", "data-disks"), ("shop.mail", "mail/data-disks")] {
            let holder = dir.path().join(at).join(format!("{id}.holder"));
            std::fs::write(&holder, "1\n2\n3\nh\n/dev/loop1").unwrap();
            let to = Path::new("/dev/loop2");
            disks.set_writer_loop(id, &token(id), to).await.unwrap();
            let now = std::fs::read_to_string(&holder).unwrap();
            assert_eq!(now, "1\n2\n3\nh\n/dev/loop2", "{id}");
        }
    }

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

        // Nothing of a copy is made for it: its image isn't where the copies look.
        std::fs::remove_file(dir.path().join("data-disks/shop.mail.img")).unwrap();
        let copies = disks.copies().unwrap();
        assert!(copies.prepare("shop.mail").is_err());
        assert!(copies.left().unwrap().is_empty());

        for id in ["shop", "shop.db"] {
            put(&format!("mail/data-disks/{id}.img"));
            assert!(!disks.exists(id).await.unwrap(), "{id}");
            put(&format!("data-disks/{id}.img"));
            assert!(disks.exists(id).await.unwrap(), "{id}");
        }
    }
}

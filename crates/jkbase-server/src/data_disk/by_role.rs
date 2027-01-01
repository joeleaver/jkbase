//! The data disks of the mail VMs in a directory of their own ([`jkbase_common::vm_paths`]), behind
//! the one [`DataDiskProvider`] everybody already uses: the id says which directory. A disk's loop stays
//! pinned for as long as its VM may run, since it opens it by a name in its jail.

use crate::vm_identity::{VmRole, split_vm_id};
use async_trait::async_trait;
use jkbase_common::vm_paths;
use jkbase_substrate::disk_copy::{Copies, PREFIX, Place};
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
        Self::named(data_dir, PREFIX)
    }

    /// The devices of its copies named `prefix`, so that a test's are told from a server's.
    pub(crate) fn named(data_dir: &Path, prefix: &'static str) -> Result<Self> {
        let side = |role, owns| side(data_dir, prefix, role, owns);
        Ok(Self {
            tenant: side(VmRole::App, |id| !id.is_some_and(is_mail))?.keeping_pins(),
            mail: side(VmRole::Mail, |id| id.is_some_and(is_mail))?.keeping_pins(),
        })
    }

    fn of(&self, id: &str) -> &LocalLoop {
        match split_vm_id(id).1 {
            VmRole::App | VmRole::Db => &self.tenant,
            VmRole::Mail => &self.mail,
        }
    }
}

fn is_mail(id: &str) -> bool {
    split_vm_id(id).1 == VmRole::Mail
}

/// The devices of both sides' copies are in one list of the kernel's. A name in it that says no disk is
/// the tenants', as all were before there were two.
fn side(
    data_dir: &Path,
    prefix: &'static str,
    role: VmRole,
    owns: fn(Option<&str>) -> bool,
) -> Result<LocalLoop> {
    let dir = vm_paths::data_disks(data_dir, role);
    let place = Place {
        prefix,
        owns,
        ..Place::new(dir.with_file_name("disk-areas"))
    };
    LocalLoop::open_with(dir, place)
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
    fn copies_of(&self, id: &str) -> Option<&Copies> {
        self.of(id).copies_of(id)
    }
    fn all_copies(&self) -> Vec<&Copies> {
        let mut all = self.tenant.all_copies();
        all.extend(self.mail.all_copies());
        all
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

    /// An id no disk can have is refused by both sides, not passed over.
    #[tokio::test]
    async fn a_pins_end_is_passed_on() {
        let dir = tempfile::tempdir().unwrap();
        let disks = DisksByRole::open(dir.path()).unwrap();
        for id in ["shop", "shop.db", "shop.mail"] {
            assert!(disks.of(id).keeps_pins(), "{id}");
            assert!(disks.close_pin(&format!("../{id}")).await.is_err());
            disks.close_pin(id).await.unwrap();
        }
    }

    /// Each side clears up what is its own, by device and by area, and between them nothing is left out.
    #[test]
    fn every_copy_is_on_one_side() {
        let dir = tempfile::tempdir().unwrap();
        let disks = DisksByRole::open(dir.path()).unwrap();
        let [app, mail] = disks.all_copies()[..] else {
            panic!("two sides");
        };
        for (id, own, other) in [
            ("shop", app, mail),
            ("shop.db", app, mail),
            ("shop.mail", mail, app),
        ] {
            let of = disks.copies_of(id).unwrap();
            assert_eq!(of.place().areas, own.place().areas, "{id}");
            for device in [own.place().live(id), own.place().frozen(id)] {
                assert_eq!(own.place().id_of(&device), Some(id));
                assert_eq!(other.place().id_of(&device), None);
            }
            // As a server of before left them, whichever directory it had.
            for at in ["disk-areas", "mail/disk-areas"] {
                std::fs::create_dir_all(dir.path().join(at).join(id)).unwrap();
            }
            assert!(other.prepare(id).is_err());
        }
        assert_eq!(app.place().left().unwrap(), ["shop", "shop.db"]);
        assert_eq!(mail.place().left().unwrap(), ["shop.mail"]);
        assert!((app.place().owns)(None) && !(mail.place().owns)(None));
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

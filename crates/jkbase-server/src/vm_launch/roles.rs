//! What a role decides about its VMs' jails: this table, and nothing else.
//!
//! A jail's name is the bare project id, so the VMs of one project are told apart by where it is: each
//! role has chroots ([`vm_paths::jails`]) and a parent cgroup of its own.

use super::Launcher;
use crate::tap::tap_identity;
use crate::vm_identity::{VmRole, vm_id, vm_size_for};
use anyhow::{Context, Result, ensure};
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_common::vm_paths;
use jkbase_orch::vm::{ApiSocket, JailConfig};
use std::ops::RangeInclusive;

/// Beside the Firecracker of the same release, as the builds find it (`boot/builds.rs`).
pub(super) const JAILER: &str = "jailer-v1.15.1-x86_64";
/// What a jail's id may be long; the bound of a cgroup's and a chroot's name.
pub(super) const ID_LEN: RangeInclusive<usize> = 1..=64;
/// What the VMM needs beside the guest's memory.
const VMM_MIB: u32 = 256;
/// A VM runs as its role's base plus the last octet of its address, so no two live ones share a uid.
const MAIL_UID_BASE: u32 = 200_000;
/// An app's and a database's slots are of one kind, and never the same one.
const TENANT_UID_BASE: u32 = 210_000;

/// The parent cgroup of the jails of `role`, never below another's: a leaf is the bare project id. **Never
/// change one while VMs may run under the old one**, they would look gone.
pub(super) fn parent_cgroup(role: VmRole) -> &'static str {
    match role {
        VmRole::App => "jkbase-app",
        VmRole::Db => "jkbase-db",
        VmRole::Mail => "jkbase-mail",
    }
}

fn uid_base(role: VmRole) -> u32 {
    match role {
        VmRole::App | VmRole::Db => TENANT_UID_BASE,
        VmRole::Mail => MAIL_UID_BASE,
    }
}

/// The uid of the VM of `role` in the slot of `tap`; its TAP belongs to it.
pub(crate) fn jail_uid(role: VmRole, tap: &str) -> Result<u32> {
    let octet = tap_identity(tap)
        .and_then(|(ip, _)| ip.rsplit_once('.')?.1.parse::<u8>().ok())
        .with_context(|| format!("{tap:?} is no VM slot's TAP"))?;
    Ok(uid_base(role) + u32::from(octet))
}

/// Whether `uid` is one a mail VM runs as: a TAP that belongs to it was a mail VM's.
pub(crate) fn is_mail_uid(uid: u32) -> bool {
    (MAIL_UID_BASE..=MAIL_UID_BASE + u32::from(u8::MAX)).contains(&uid)
}

impl Launcher {
    /// To find or to end what is there, by the name alone: whose uid it is isn't looked at, and it has that
    /// of no slot.
    pub(super) fn jail_by_name(&self, project: &str, role: VmRole) -> Result<JailConfig> {
        self.jail(project, role, uid_base(role))
    }

    /// The jail of the VM of `role` of `project`.
    pub(super) fn jail(&self, project: &str, role: VmRole, uid: u32) -> Result<JailConfig> {
        // The jail refuses it too, but says less.
        ensure!(
            ID_LEN.contains(&project.len()),
            "project id {project:?} is too long for a VM ({} characters at most)",
            ID_LEN.end()
        );
        let size = vm_size_for(role);
        let mib = |mib: u32| u64::from(mib) << 20;
        let with_vmm = mib(size.mem_size_mib + VMM_MIB);
        // Swap has a bound because all VMs of the host share it.
        let (memory, swap, cpus) = match role {
            VmRole::App | VmRole::Db => (with_vmm, with_vmm, size.vcpu_count + 1),
            VmRole::Mail => (mib(MAIL_VM_SHARE_MIB), 0, 1),
        };
        Ok(JailConfig {
            jailer_bin: self.firecracker_bin.with_file_name(JAILER),
            id: project.to_string(),
            uid,
            chroot_base: vm_paths::jails(&self.data_dir, role),
            cgroup_mount: self.cgroup_mount.clone(),
            parent_cgroup: parent_cgroup(role).into(),
            api_socket: match role {
                // An earlier release finds a VM by the end of this path, and has to be able to end one
                // that is newer than itself.
                VmRole::App | VmRole::Db => ApiSocket::Named(vm_id(project, role)),
                VmRole::Mail => ApiSocket::Plain,
            },
            memory_max_bytes: memory,
            swap_max_bytes: swap,
            cpu_max: format!("{}00000 100000", cpus),
            pids_max: 32,
            ram_snapshots: match role {
                VmRole::App | VmRole::Db => true,
                VmRole::Mail => false,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::launcher;
    use super::*;
    use crate::platform::RUNTIME_CGROUP_PARENT;
    use crate::tap::slot_identity;
    use std::collections::BTreeSet;
    use std::path::Path;

    /// Two VMs with one uid could open each other's files. An app's and a database's never have the
    /// same slot, and a mail VM's uids are apart.
    #[test]
    fn each_slot_has_a_uid_of_its_own() {
        let of = |role| -> BTreeSet<u32> {
            (2..=254u8)
                .map(|o| jail_uid(role, &slot_identity(o).0).unwrap())
                .collect()
        };
        let (app, db, mail) = (of(VmRole::App), of(VmRole::Db), of(VmRole::Mail));
        assert_eq!(app, (210_002..=210_254).collect());
        assert_eq!(db, app);
        assert_eq!(mail, (200_002..=200_254).collect());
        assert!(mail.iter().all(|u| is_mail_uid(*u)) && !app.iter().any(|u| is_mail_uid(*u)));
        assert!(!is_mail_uid(0) && !is_mail_uid(199_999) && !is_mail_uid(200_256));
        for role in VmRole::ALL {
            assert!(jail_uid(*role, "tap253").is_err() && jail_uid(*role, "eth0").is_err());
        }
    }

    /// The table, spelled out.
    #[test]
    fn a_jail_is_apart_and_limited_by_its_role() {
        let dir = tempfile::tempdir().unwrap();
        let l = launcher(dir.path());
        let named = |n: &str| ApiSocket::Named(n.into());
        for role in VmRole::ALL {
            let jail = l.jail("shop", *role, 7).unwrap();
            let (cgroup, chroots, memory, swap, cpu, socket, ram) = match role {
                VmRole::App => {
                    let (max, cpu) = (3328, "500000 100000");
                    ("jkbase-app", "jail/app", max, max, cpu, named("shop"), true)
                }
                VmRole::Db => {
                    let (max, cpu) = (1280, "200000 100000");
                    (
                        "jkbase-db",
                        "jail/db",
                        max,
                        max,
                        cpu,
                        named("shop.db"),
                        true,
                    )
                }
                // Where a mail VM of an earlier server has it.
                VmRole::Mail => {
                    let (cpu, plain) = ("100000 100000", ApiSocket::Plain);
                    ("jkbase-mail", "mail/jail", 640, 0, cpu, plain, false)
                }
            };
            assert_eq!((jail.id.as_str(), jail.uid), ("shop", 7));
            assert_eq!(jail.parent_cgroup, cgroup);
            assert_eq!(jail.chroot_base, dir.path().join("data").join(chroots));
            let limits = (jail.memory_max_bytes >> 20, jail.swap_max_bytes >> 20);
            assert_eq!(limits, (memory, swap), "{role:?}");
            assert_eq!((jail.cpu_max.as_str(), jail.pids_max), (cpu, 32));
            assert_eq!((&jail.api_socket, jail.ram_snapshots), (&socket, ram));
            jail.api_socket.path().unwrap();
            assert_eq!(jail.jailer_bin, dir.path().join("fc").join(JAILER));
            assert!(!Path::new(RUNTIME_CGROUP_PARENT).ends_with(cgroup));
            assert!(l.jail(&"a".repeat(64), *role, 7).is_ok());
            assert!(l.jail(&"a".repeat(65), *role, 7).is_err());
            assert!(l.jail("", *role, 7).is_err());
        }
    }
}

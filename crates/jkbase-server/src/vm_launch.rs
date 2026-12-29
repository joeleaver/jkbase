//! How a VM's Firecracker is started, restored, adopted and reaped, by role: an app's or a
//! database's as ever, a mail VM's in a jail ([`jkbase_orch::vm`]). **Everything that does one of
//! these for an id that may be a mail VM's comes here**: a jailed Firecracker has no host path in
//! its command line, so a search for one ([`reap_firecracker`]) would call it gone while it writes.
//!
//! P0-MBX-JAIL: no jail, no mail VM. Nothing here falls back to an unjailed start, and a reap that
//! can't prove death is an error; its caller then frees neither disk nor slot.

use crate::platform::{PlatformState, RUNTIME_CGROUP_PARENT};
use crate::tap::tap_identity;
use crate::vm_identity::{VmRole, split_vm_id};
use crate::vm_runtime::reap_firecracker;
use anyhow::{Context, Result, ensure};
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_common::vm_paths;
use jkbase_orch::vm::{JailConfig, VmConfig, VmInstance, reap_jail};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const CGROUP_MOUNT: &str = "/sys/fs/cgroup";
/// Beside the Firecracker of the same release, as the builds find it (`boot/builds.rs`).
const JAILER: &str = "jailer-v1.15.1-x86_64";
/// A jail is under its Firecracker's name.
const FIRECRACKER: &str = "firecracker-v1.15.1-x86_64";
/// The mail jails' own parent, never below the tenants' one: a leaf is the bare project id. Never
/// change it while VMs may run under the old one, they would look gone.
const MAIL_CGROUP: &str = "jkbase-mail";
/// A mail VM runs as this plus the last octet of its address, so no two live ones share a uid.
const MAIL_UID_BASE: u32 = 200_000;
const MAIL_CPU_MAX: &str = "100000 100000";
const MAIL_PIDS_MAX: u32 = 32;

/// The uid of the mail VM in the slot of `tap`; its TAP belongs to it.
pub(crate) fn mail_uid(tap: &str) -> Result<u32> {
    let octet = tap_identity(tap)
        .and_then(|(ip, _)| ip.rsplit_once('.')?.1.parse::<u8>().ok())
        .with_context(|| format!("{tap:?} is no VM slot's TAP"))?;
    Ok(MAIL_UID_BASE + u32::from(octet))
}

/// Whether the disk of `id` may be let go after an attempt to stop its VM that ended so.
pub(crate) fn frees_disk(id: &str, stopped: &Result<()>) -> bool {
    match split_vm_id(id).1 {
        VmRole::App | VmRole::Db => true,
        VmRole::Mail => stopped.is_ok(),
    }
}

#[derive(Clone)]
pub(crate) struct Launcher {
    data_dir: PathBuf,
    firecracker_bin: PathBuf,
    cgroup_mount: PathBuf,
}

impl Launcher {
    pub(crate) fn of(plat: &PlatformState) -> Self {
        Self {
            data_dir: plat.data_dir.clone(),
            firecracker_bin: plat.firecracker_bin.clone(),
            cgroup_mount: Self::cgroup_mount(&plat.data_dir),
        }
    }

    /// To end the VMs of a server that is stopped, and nothing else: it knows no Firecracker to start.
    pub(crate) fn without_server(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.into(),
            firecracker_bin: FIRECRACKER.into(),
            cgroup_mount: Self::cgroup_mount(data_dir),
        }
    }

    #[cfg(not(test))]
    fn cgroup_mount(_: &Path) -> PathBuf {
        CGROUP_MOUNT.into()
    }

    /// A test's own, if it has made one: a jail there is as stuck as the test wants.
    #[cfg(test)]
    fn cgroup_mount(data_dir: &Path) -> PathBuf {
        let own = data_dir.join("cgroup");
        match own.exists() {
            true => own,
            false => CGROUP_MOUNT.into(),
        }
    }

    /// Whether the VM `id` runs in a jail whenever it runs.
    pub(crate) fn is_jailed(id: &str) -> bool {
        split_vm_id(id).1 == VmRole::Mail
    }

    fn run(&self, id: &str) -> PathBuf {
        vm_paths::run(&self.data_dir, id)
    }

    fn jail(&self, project: &str, uid: u32) -> Result<JailConfig> {
        // The jail refuses it too, but says less.
        ensure!(
            (1..=64).contains(&project.len()),
            "project id {project:?} is too long for a mail VM (64 characters at most)"
        );
        Ok(JailConfig {
            jailer_bin: self.firecracker_bin.with_file_name(JAILER),
            id: project.to_string(),
            uid,
            chroot_base: vm_paths::mail_jails(&self.data_dir),
            cgroup_mount: self.cgroup_mount.clone(),
            parent_cgroup: MAIL_CGROUP.into(),
            memory_max_bytes: u64::from(MAIL_VM_SHARE_MIB) << 20,
            cpu_max: MAIL_CPU_MAX.into(),
            pids_max: MAIL_PIDS_MAX,
        })
    }

    /// The jail of the VM `config` describes, and that config as a jail takes it.
    fn jailed(&self, project: &str, config: &VmConfig) -> Result<(JailConfig, VmConfig)> {
        let tap = config
            .tap_device
            .as_deref()
            .context("a mail VM has a TAP")?;
        let mut config = config.clone();
        config.runtime_cgroup_parent = None; // the jail's own
        Ok((self.jail(project, mail_uid(tap)?)?, config))
    }

    pub(crate) async fn start(&self, id: &str, config: &VmConfig) -> Result<VmInstance> {
        let (project, role) = split_vm_id(id);
        match role {
            VmRole::App | VmRole::Db => VmInstance::start(id, config, &self.run(id)).await,
            VmRole::Mail => {
                let (jail, config) = self.jailed(project, config)?;
                std::fs::create_dir_all(&jail.chroot_base)?;
                VmInstance::start_jailed(id, &config, &jail, &self.run(id)).await
            }
        }
    }

    pub(crate) async fn restore(
        &self,
        id: &str,
        config: &VmConfig,
        snapshot: &Path,
        mem: &Path,
    ) -> Result<VmInstance> {
        let (project, role) = split_vm_id(id);
        let run = self.run(id);
        match role {
            VmRole::App | VmRole::Db => {
                VmInstance::restore_from_snapshot(id, config, &run, snapshot, mem).await
            }
            VmRole::Mail => {
                let (jail, config) = self.jailed(project, config)?;
                std::fs::create_dir_all(&jail.chroot_base)?;
                VmInstance::restore_jailed(id, &config, &jail, &run, snapshot, mem).await
            }
        }
    }

    /// Take over a Firecracker that outlived the last server. For a mail VM only if it still runs
    /// as the uid of `tap`'s slot, in its jail and under its limits.
    pub(crate) fn adopt(
        &self,
        id: &str,
        tap: &str,
        pid: u32,
        starttime: u64,
    ) -> Result<VmInstance> {
        let (project, role) = split_vm_id(id);
        let run = self.run(id);
        match role {
            VmRole::App | VmRole::Db => Ok(VmInstance::adopt(
                id,
                &run,
                pid,
                starttime,
                Some(Path::new(RUNTIME_CGROUP_PARENT)),
            )),
            VmRole::Mail => {
                let jail = self.jail(project, mail_uid(tap)?)?;
                VmInstance::adopt_jailed(id, &self.firecracker_bin, &jail, &run, pid, starttime)
            }
        }
    }

    /// Kill whatever runs as `id`. `Ok` only once it is proven gone.
    pub(crate) async fn reap(&self, id: &str) -> Result<(), String> {
        let (project, role) = split_vm_id(id);
        match role {
            VmRole::App | VmRole::Db => reap_firecracker(id).await,
            // No jail ever had such a name, and a project's teardown asks for every project.
            VmRole::Mail if !(1..=64).contains(&project.len()) => Ok(()),
            VmRole::Mail => {
                // A jail is found by its name; the uid isn't looked at.
                let jail = self
                    .jail(project, MAIL_UID_BASE)
                    .map_err(|e| format!("{e:#}"))?;
                reap_jail(project, &self.firecracker_bin, &jail, &self.run(id))
                    .await
                    .and_then(|()| self.remove_old_chroots(project))
                    .map_err(|e| format!("{e:#}"))
            }
        }
    }

    /// Where the kernel counts what the mail VM `id` uses.
    pub(crate) fn jail_cgroup(&self, id: &str) -> PathBuf {
        (self.cgroup_mount.join(MAIL_CGROUP)).join(split_vm_id(id).0)
    }

    /// `Ok` if no process can be in the jail of the mail VM `id`, as [`reap`](Self::reap) tells it,
    /// but without a kill or a wait.
    pub(crate) fn jail_is_clear(&self, id: &str) -> Result<()> {
        let leaf = self.jail_cgroup(id);
        ensure!(!leaf.try_exists()?, "its jail is still there");
        Ok(())
    }

    /// What runs in the jail of the mail VM `id`, by its cgroup: that says the project, not the data dir.
    pub(crate) fn jail_processes(&self, id: &str) -> Result<Vec<u32>> {
        let leaf = self.jail_cgroup(id);
        if !leaf.try_exists()? {
            return Ok(Vec::new());
        }
        let procs = std::fs::read_to_string(leaf.join("cgroup.procs"))
            .with_context(|| format!("what runs in {}", leaf.display()))?;
        let pid = |l: &str| l.parse().with_context(|| format!("no process id: {l:?}"));
        procs.lines().map(pid).collect()
    }

    /// The chroots of a jail that is proven empty, under every Firecracker release that ever ran:
    /// `reap_jail` knows only the present one's.
    fn remove_old_chroots(&self, project: &str) -> Result<()> {
        let chroots = vm_paths::mail_jails(&self.data_dir);
        for release in subdirs(&chroots)? {
            let old = chroots.join(release).join(project);
            match std::fs::remove_dir_all(&old) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("remove {}", old.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Where a jail of the mail VM `id` is or was, under every Firecracker release that ever ran. None
    /// for any other VM.
    pub(crate) fn chroot_roots(&self, id: &str) -> std::io::Result<Vec<PathBuf>> {
        if !Self::is_jailed(id) {
            return Ok(Vec::new());
        }
        let project = split_vm_id(id).0;
        let chroots = vm_paths::mail_jails(&self.data_dir);
        let releases = subdirs(&chroots)?.into_iter();
        Ok(releases
            .map(|r| chroots.join(r).join(project).join("root"))
            .collect())
    }

    /// The projects something is left of in a mail jail: a VM that outlived the last server, or
    /// what a crash left. By cgroup and by chroot, since either may be there without the other.
    pub(crate) fn mail_jails(&self) -> std::io::Result<Vec<String>> {
        let chroots = vm_paths::mail_jails(&self.data_dir);
        let mut found = BTreeSet::new();
        // One directory per Firecracker release that ever ran.
        for release in subdirs(&chroots)? {
            found.extend(subdirs(&chroots.join(release))?);
        }
        found.extend(subdirs(&self.cgroup_mount.join(MAIL_CGROUP))?);
        Ok(found.into_iter().collect())
    }
}

fn subdirs(dir: &Path) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        r => r?,
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            names.extend(entry.file_name().into_string());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tap::slot_identity;

    fn launcher(dir: &Path) -> Launcher {
        Launcher {
            data_dir: dir.join("data"),
            firecracker_bin: dir.join("fc/firecracker"),
            cgroup_mount: dir.join("cg"),
        }
    }

    #[test]
    fn each_slot_has_a_uid_of_its_own_above_the_builds() {
        let uids: BTreeSet<u32> = (2..=254u8)
            .map(|o| mail_uid(&slot_identity(o).0).unwrap())
            .collect();
        assert_eq!(uids.len(), 253);
        assert_eq!(
            (uids.first(), uids.last()),
            (Some(&200_002), Some(&200_254))
        );
        assert!(mail_uid("tap253").is_err());
    }

    #[test]
    fn a_mail_jail_is_apart_and_limited() {
        let dir = tempfile::tempdir().unwrap();
        let l = launcher(dir.path());
        let jail = l.jail("shop", 200_005).unwrap();
        assert_eq!(jail.id, "shop");
        assert_eq!(jail.jailer_bin, dir.path().join("fc").join(JAILER));
        assert_eq!(jail.chroot_base, dir.path().join("data/mail/jail"));
        assert_eq!(jail.memory_max_bytes, 640 << 20);
        assert_eq!(
            (jail.cpu_max.as_str(), jail.pids_max),
            ("100000 100000", 32)
        );
        assert!(!Path::new(RUNTIME_CGROUP_PARENT).ends_with(&jail.parent_cgroup));
        assert!(l.jail(&"a".repeat(64), 200_005).is_ok());
        assert!(l.jail(&"a".repeat(65), 200_005).is_err());
    }

    /// A jail whose process won't go is an error, however little there is to find by path.
    #[tokio::test(start_paused = true)]
    async fn a_mail_vm_is_gone_only_when_its_jail_is() {
        let dir = tempfile::tempdir().unwrap();
        let l = launcher(dir.path());
        l.reap("shop.mail").await.expect("there is none");
        let long = format!("{}.mail", "a".repeat(65));
        l.reap(&long).await.expect("there can't be one");
        // A leaf that can't be removed, as one with a process in it.
        let leaf = dir.path().join("cg").join(MAIL_CGROUP).join("shop");
        std::fs::create_dir_all(leaf.join("held")).unwrap();
        assert!(l.reap("shop.mail").await.is_err());
        assert!(l.jail_is_clear("shop.mail").is_err() && l.jail_is_clear("blog.mail").is_ok());
        assert_eq!(l.mail_jails().unwrap(), ["shop"]);
    }

    #[test]
    fn leftovers_are_found_by_chroot_or_by_cgroup() {
        let dir = tempfile::tempdir().unwrap();
        let l = launcher(dir.path());
        assert!(l.mail_jails().unwrap().is_empty());
        for d in [
            "data/mail/jail/fc-1/a",
            "data/mail/jail/fc-2/b",
            "cg/jkbase-mail/c",
        ] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        assert_eq!(l.mail_jails().unwrap(), ["a", "b", "c"]);
    }

    #[test]
    fn a_mail_vms_chroots_are_found_under_every_release() {
        let dir = tempfile::tempdir().unwrap();
        let l = launcher(dir.path());
        assert!(l.chroot_roots("a.mail").unwrap().is_empty());
        let jails = dir.path().join("data/mail/jail");
        for d in ["old/a", "firecracker/a"] {
            std::fs::create_dir_all(jails.join(d)).unwrap();
        }
        let mut roots = l.chroot_roots("a.mail").unwrap();
        roots.sort();
        let want = ["firecracker/a/root", "old/a/root"].map(|d| jails.join(d));
        assert_eq!(roots, want);
        assert!(l.chroot_roots("a").unwrap().is_empty(), "an app has none");
    }

    #[tokio::test]
    async fn a_reap_takes_the_chroot_of_an_earlier_release_too() {
        let dir = tempfile::tempdir().unwrap();
        let l = launcher(dir.path());
        for d in ["old/a", "old/b", "firecracker/a"] {
            std::fs::create_dir_all(dir.path().join("data/mail/jail").join(d).join("root"))
                .unwrap();
        }
        l.reap("a.mail").await.unwrap();
        assert_eq!(l.mail_jails().unwrap(), ["b"]);
    }
}

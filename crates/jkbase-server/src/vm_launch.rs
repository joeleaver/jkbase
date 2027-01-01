//! How a VM's Firecracker is started, restored, adopted and reaped. All VMs are launched the same way, as
//! a role's row in [`roles`] describes. **Everything that does one of these comes here.**
//!
//! A host may still run VMs an earlier release started, which are of another [`Kind`]. Which one a VM
//! is says the VM itself, or the kernel ([`earlier`]), never its role and never its command line. Both
//! kinds are reaped by the one [`Launcher::reap`], since whoever frees a disk or a slot can't know which
//! of them left something.
//!
//! P0-JAIL: a jail that can't be made is an error, with no fallback.
//! A reap that can't prove death is one too, and its caller then frees neither disk nor slot
//! ([`crate::vm_end`]).

use crate::platform::{PlatformState, RUNTIME_CGROUP_PARENT};
use crate::vm_identity::{VmRole, split_vm_id};
use anyhow::{Context, Result, anyhow, bail, ensure};
use jkbase_common::vm_paths;
use jkbase_orch::vm::{JailConfig, VmConfig, VmInstance, reap_jail};
use roles::{ID_LEN, parent_cgroup};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(crate) mod earlier;
mod roles;
pub(crate) use roles::{is_mail_uid, jail_uid};

const CGROUP_MOUNT: &str = "/sys/fs/cgroup";
/// A jail is under its Firecracker's name.
const FIRECRACKER: &str = "firecracker-v1.15.1-x86_64";

/// How a VM was started, which decides how it is adopted, snapshotted and ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// As this release starts all.
    Current,
    /// As earlier releases started an app's or a database's VM. There is one only if it was found
    /// running at the server's start, if a snapshot of such a VM was restored, or if the operator asked
    /// for it (`--earlier-launch`). Never a mail VM.
    Earlier,
}

impl Kind {
    /// Of a VM we have a handle of.
    pub(crate) fn of(vm: &VmInstance) -> Self {
        match vm.is_jailed() {
            true => Self::Current,
            false => Self::Earlier,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Launcher {
    data_dir: PathBuf,
    firecracker_bin: PathBuf,
    cgroup_mount: PathBuf,
    earlier_launch: bool,
}

impl Launcher {
    pub(crate) fn of(plat: &PlatformState) -> Self {
        Self {
            data_dir: plat.data_dir.clone(),
            firecracker_bin: plat.firecracker_bin.clone(),
            cgroup_mount: Self::cgroup_mount(&plat.data_dir),
            earlier_launch: plat.earlier_launch,
        }
    }

    /// To end the VMs of a server that is stopped, and nothing else: it knows no Firecracker to start.
    pub(crate) fn without_server(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.into(),
            firecracker_bin: FIRECRACKER.into(),
            cgroup_mount: Self::cgroup_mount(data_dir),
            earlier_launch: false,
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

    /// The kind of every VM of `role` that is started now, unless it is restored from a snapshot, which
    /// has its own ([`crate::wake::snapshot_restore_decision`]).
    pub(crate) fn starts_as(&self, role: VmRole) -> Kind {
        match role {
            VmRole::App | VmRole::Db if self.earlier_launch => Kind::Earlier,
            VmRole::App | VmRole::Db | VmRole::Mail => Kind::Current,
        }
    }

    fn run(&self, id: &str) -> PathBuf {
        vm_paths::run(&self.data_dir, id)
    }

    /// The jail of the VM `config` describes.
    async fn jail_for(&self, id: &str, config: &VmConfig) -> Result<JailConfig> {
        let (project, role) = split_vm_id(id);
        let tap = config.tap_device.as_deref().context("a VM has a TAP")?;
        let jail = self.jail(project, role, jail_uid(role, tap)?)?;
        // P0-TAP: every slot's TAP has an owner.
        crate::tap::none_ownerless().await?;
        std::fs::create_dir_all(&jail.chroot_base)?;
        Ok(jail)
    }

    /// What every launch in a jail needs of this host, asked without one.
    pub(crate) async fn can_launch(&self, role: VmRole) -> Result<()> {
        let jailer = self.firecracker_bin.with_file_name(roles::JAILER);
        for bin in [&self.firecracker_bin, &jailer] {
            ensure!(bin.is_file(), "{} is missing", bin.display());
        }
        jkbase_orch::jailer::host_is_ready(roles::any_uid(role)).await?;
        crate::tap::none_ownerless().await
    }

    pub(crate) async fn start(&self, id: &str, config: &VmConfig) -> Result<VmInstance> {
        let kind = self.starts_as(split_vm_id(id).1);
        let config = config_for(kind, config);
        match kind {
            Kind::Current => {
                let jail = self.jail_for(id, &config).await?;
                VmInstance::start_jailed(id, &config, &jail, &self.run(id)).await
            }
            Kind::Earlier => VmInstance::start(id, &config, &self.run(id)).await,
        }
    }

    /// `kind`: the one the snapshot was taken of. It names its files as that kind sees them.
    pub(crate) async fn restore(
        &self,
        id: &str,
        config: &VmConfig,
        kind: Kind,
        snapshot: &Path,
        mem: &Path,
    ) -> Result<VmInstance> {
        let (config, run) = (config_for(kind, config), self.run(id));
        match (kind, split_vm_id(id).1) {
            (Kind::Current, _) => {
                let jail = self.jail_for(id, &config).await?;
                VmInstance::restore_jailed(id, &config, &jail, &run, snapshot, mem).await
            }
            (Kind::Earlier, VmRole::App | VmRole::Db) => {
                VmInstance::restore_from_snapshot(id, &config, &run, snapshot, mem).await
            }
            (Kind::Earlier, VmRole::Mail) => bail!("{id} is never of the earlier kind"),
        }
    }

    /// Take over a Firecracker that outlived the last server, whose guest answers: one that is still
    /// being snapshotted would lose the RAM it is written to. One of the current kind only if it still is as
    /// a launch makes it, with the uid of `tap`'s slot, its jail and its limits. Where something of the other
    /// kind is there beside it, neither can be trusted to be the VM.
    pub(crate) fn adopt(
        &self,
        id: &str,
        tap: &str,
        pid: u32,
        starttime: u64,
    ) -> Result<VmInstance> {
        let (project, role) = split_vm_id(id);
        let run = self.run(id);
        let earlier = self.earlier_running(id)?;
        match self.kind_of(id, pid)? {
            Some(Kind::Current) => {
                ensure!(earlier.is_empty(), "another one of an earlier start runs");
                let jail = self.jail(project, role, jail_uid(role, tap)?)?;
                VmInstance::adopt_jailed(id, &self.firecracker_bin, &jail, &run, pid, starttime)
            }
            Some(Kind::Earlier) => {
                self.jail_is_clear(id)?;
                ensure!(
                    earlier.iter().all(|other| *other == pid),
                    "more than one runs"
                );
                let cgroups = Some(Path::new(RUNTIME_CGROUP_PARENT));
                Ok(VmInstance::adopt(id, &run, pid, starttime, cgroups))
            }
            None => bail!("process {pid} is not the VM's Firecracker"),
        }
    }

    /// The kind process `pid` is of as the VM `id`, as the kernel has it. `None`: it isn't that VM's.
    pub(crate) fn kind_of(&self, id: &str, pid: u32) -> Result<Option<Kind>> {
        if self.jail_processes(id)?.contains(&pid) {
            return Ok(Some(Kind::Current));
        }
        let earlier = match split_vm_id(id).1 {
            VmRole::App | VmRole::Db => {
                earlier::is_one(Path::new("/proc"), pid).map_err(|e| anyhow!(e))?
            }
            VmRole::Mail => false,
        };
        Ok(earlier.then_some(Kind::Earlier))
    }

    /// The Firecrackers of [`Kind::Earlier`] that run as the VM `id`.
    pub(crate) fn earlier_running(&self, id: &str) -> Result<Vec<u32>> {
        match split_vm_id(id).1 {
            VmRole::App | VmRole::Db => {}
            VmRole::Mail => return Ok(Vec::new()),
        }
        let found = earlier::running(Path::new("/proc"), id).map_err(|e| anyhow!(e))?;
        Ok(found.into_iter().map(|fc| fc.pid).collect())
    }

    /// Kill whatever runs as `id`, of either kind. `Ok` only once both are proven gone; the one that
    /// goes is ended whatever becomes of the other. The jail comes last, so that
    /// what was still on its way into it when we looked is ended there.
    pub(crate) async fn reap(&self, id: &str) -> Result<(), String> {
        let earlier = match split_vm_id(id).1 {
            VmRole::App | VmRole::Db => earlier::reap(id).await,
            VmRole::Mail => Ok(()),
        };
        match (earlier, self.reap_its_jail(id).await) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e),
            (Err(a), Err(b)) => Err(format!("{a}; {b}")),
        }
    }

    async fn reap_its_jail(&self, id: &str) -> Result<(), String> {
        let (project, role) = split_vm_id(id);
        // No jail ever had such a name, and a project's teardown asks for every project.
        if !ID_LEN.contains(&project.len()) {
            return Ok(());
        }
        let reaped = async {
            let jail = self.jail_by_name(project, role)?;
            reap_jail(project, &self.firecracker_bin, &jail, &self.run(id)).await
        };
        reaped.await.map_err(|e| format!("{e:#}"))
    }

    /// Where the kernel counts what `vm`, the VM `id`, uses.
    pub(crate) fn cgroup_of(&self, id: &str, vm: &VmInstance) -> PathBuf {
        match Kind::of(vm) {
            Kind::Current => self.jail_cgroup(id),
            Kind::Earlier => Path::new(RUNTIME_CGROUP_PARENT).join(id),
        }
    }

    fn jail_cgroup(&self, id: &str) -> PathBuf {
        let (project, role) = split_vm_id(id);
        self.cgroup_mount.join(parent_cgroup(role)).join(project)
    }

    /// `Ok` if no process can be in the jail of the VM `id`, proven as [`reap`](Self::reap) proves it, by
    /// removing its cgroup, which the kernel refuses while anything is in there or below; but without a
    /// kill or a wait. So a leaf that a crash left empty is in nobody's way. Under the VM's lock, as a
    /// jail that is being made has an empty one too.
    pub(crate) fn jail_is_clear(&self, id: &str) -> Result<()> {
        match std::fs::remove_dir(self.jail_cgroup(id)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e).context("its jail is still there"),
            _ => Ok(()),
        }
    }

    /// What runs in the jail of the VM `id`, by its cgroup: that says the project, not the data dir.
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

    /// Where the Firecracker of the VM `id` may listen in a jail.
    pub(crate) fn sockets(&self, id: &str) -> Result<Vec<PathBuf>> {
        let (project, role) = split_vm_id(id);
        let socket = self.jail_by_name(project, role)?.api_socket.path()?;
        let roots = self.chroot_roots(id)?.into_iter();
        Ok(roots.map(|r| r.join(&socket)).collect())
    }

    /// Where a jail of the VM `id` is or was, under every Firecracker release that ever ran.
    pub(crate) fn chroot_roots(&self, id: &str) -> std::io::Result<Vec<PathBuf>> {
        let (project, role) = split_vm_id(id);
        let chroots = vm_paths::jails(&self.data_dir, role);
        let releases = subdirs(&chroots)?.into_iter();
        Ok(releases
            .map(|r| chroots.join(r).join(project).join("root"))
            .collect())
    }

    /// The projects something is left of in a jail of `role`: a VM that outlived the last server, or
    /// what a crash left. By cgroup and by chroot, since either may be there without the other.
    pub(crate) fn jails(&self, role: VmRole) -> std::io::Result<Vec<String>> {
        let chroots = vm_paths::jails(&self.data_dir, role);
        let mut found = BTreeSet::new();
        // One directory per Firecracker release that ever ran.
        for release in subdirs(&chroots)? {
            found.extend(subdirs(&chroots.join(release))?);
        }
        found.extend(subdirs(&self.cgroup_mount.join(parent_cgroup(role)))?);
        Ok(found.into_iter().collect())
    }
}

/// `config`, with the cgroup that a VM of `kind` is told to be put into, if any.
fn config_for(kind: Kind, config: &VmConfig) -> VmConfig {
    let mut config = config.clone();
    config.runtime_cgroup_parent = match kind {
        Kind::Current => None,
        Kind::Earlier => Some(RUNTIME_CGROUP_PARENT.into()),
    };
    config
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
#[path = "vm_launch/launch_tests.rs"]
mod tests;

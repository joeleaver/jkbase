//! Runtime VMs under the Firecracker `jailer`: the same [`VmInstance`], started, snapshotted,
//! restored and adopted inside a chroot, as a uid of its own, with hard limits on memory, CPU and
//! processes. The VM's role decides the limits ([`JailConfig`]).
//!
//! **Once the guest runs, assume the VMM is the attacker's.**
//! - **P0-JAIL-1** It can create nothing on the host's disk. The jailer gives it four directories;
//!   they are root's again before it hears of a guest. (Its copy of the Firecracker program stays its
//!   own: one file, which the host never runs.) What it writes at a hibernate exists by then, on the
//!   disk or in RAM ([`ram`]).
//! - **P0-JAIL-2** The host doesn't trust the chroot even so. It stages every file before the spawn
//!   and afterwards opens, creates or renames nothing by a path in there: the snapshot files are
//!   made outside and hard-linked in, so a hibernate finds them outside again. The API socket is an
//!   exception: each connection must end at this VM's own process, and answers are bounded in size
//!   and time ([`FirecrackerClient::pinned`]). So are the snapshot files in RAM, which an adoption
//!   finds again, and the end ([`clear`]): both go by descriptor, through no link.
//! - **P0-JAIL-3** Fail closed: no VM is configured before its uid and each limit were read back.
//! - **P0-JAIL-4** Death is the *cgroup's*: no process left in the leaf, not just the one we knew.
//!   A jailed VMM's command line has no host path, so nothing that searches for one finds it.
//! - **P0-JAIL-5** What was opened to a VM's gid is root's alone again before the VM counts as gone
//!   ([`clear`]): the gid is another VM's next.
//! - **P0-JAIL-6** It makes no connections of its own ([`own_sockets`]).

use super::data_drive::{self, DataDrive};
use super::{FcHandle, VmConfig, VmInstance};
use crate::fc_process::proc_alive_at;
use crate::firecracker::FirecrackerClient;
use crate::jailer::{JailerConfig, JailerLayout, chown_to, sanitize_id};
use crate::own_sockets;
use anyhow::{Context, Result, bail, ensure};
use ram::RamFiles;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::process::Child;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{info, warn};

mod clear;
mod config;
mod limits;
mod ram;
mod snapshots;
mod staging;
pub use config::{ApiSocket, JailConfig};
pub(super) use ram::{BESIDES_GUEST, Raised};

/// Uids below this belong to the system, to people, or to build VMs.
const FIRST_UID: u32 = 100_001;
/// How long the last process of a jail may take to go after SIGKILL.
const REAP_WAIT: Duration = Duration::from_secs(30);
/// For the exit status of one that is dead already.
const COLLECT_WAIT: Duration = Duration::from_secs(1);
/// For the VMM to answer after its spawn, and how often it is looked for: a wake waits for this.
const SOCKET_WAIT: Duration = Duration::from_secs(5);
const SOCKET_POLL: Duration = Duration::from_millis(5);
/// For the resume of a restored VM, which first does the I/O its guest had begun.
const RESUME_WAIT: Duration = Duration::from_secs(300);

/// Chroot-relative paths.
const KERNEL: &str = "drives/kernel";
const SNAP_IN: (&str, &str) = ("snap/from.snapshot", "snap/from.mem");
const SNAP_OUT: (&str, &str) = ("snap/to.snapshot", "snap/to.mem");

/// A VM's jail, for as long as the VM exists.
pub(super) struct Jail {
    config: JailConfig,
    layout: JailerLayout,
    /// Where the next hibernate's files are, outside the chroot.
    next: (PathBuf, PathBuf),
    /// Where one in RAM is written, if this jail has that. Whoever holds it is the only one who does.
    ram: Option<Arc<Mutex<RamFiles>>>,
    /// A snapshot in RAM that ended for us without Firecracker's word: see [`Unfinished`].
    unfinished: std::sync::Mutex<Option<Raised>>,
}

impl Jail {
    fn new(config: &JailConfig, fc_bin: &Path, vm_dir: &Path) -> Result<Self> {
        ensure!(
            sanitize_id(&config.id).is_ok_and(|s| s == config.id),
            "jail id {:?} is not 1 to 64 of [A-Za-z0-9-]",
            config.id
        );
        ensure!(
            config.uid >= FIRST_UID,
            "jail uid {} is not one of the jails'",
            config.uid
        );
        let exec = fc_bin
            .file_name()
            .and_then(|n| n.to_str())
            .context("Firecracker binary has no file name")?;
        Ok(Self {
            layout: JailerLayout::new(
                &config.chroot_base,
                &config.cgroup_mount,
                &config.parent_cgroup,
                exec,
                &config.id,
            )
            .with_api_socket(config.api_socket.path()?),
            config: config.clone(),
            next: (vm_dir.join("next.snapshot"), vm_dir.join("next.mem")),
            ram: None,
            unfinished: Default::default(),
        })
    }

    fn jailer(&self, fc_bin: &Path, mem_mib: u32) -> JailerConfig {
        JailerConfig {
            jailer_bin: self.config.jailer_bin.clone(),
            firecracker_bin: fc_bin.to_owned(),
            id: self.config.id.clone(),
            uid: self.config.uid,
            gid: self.config.uid,
            chroot_base: self.config.chroot_base.clone(),
            parent_cgroup: self.config.parent_cgroup.clone(),
            cgroups: self
                .limits()
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            // The largest file it has to write is the snapshot of the guest's memory. This also
            // bounds the console log. The data disk is a block device, which this doesn't count.
            resource_limits: vec![(
                "fsize".into(),
                ((u64::from(mem_mib) + 64) << 20).to_string(),
            )],
            netns: None,
            // At `Info` it writes a line or more per request, on the thread that answers and with the
            // VM paused: a slow disk under the console log would keep the VM so.
            log_level: Some("Warn"),
        }
    }

    pub(super) fn data_drive(&self) -> DataDrive {
        DataDrive::jailed(&self.layout.chroot_root, self.config.uid)
    }

    /// Start the VMM and wait until it answers, jailed as asked.
    async fn spawn(&self, config: &VmConfig, vm_dir: &Path) -> Result<(Child, FirecrackerClient)> {
        let log = crate::console_log::fresh(&vm_dir.join("console.log"))
            .context("failed to create VM console log")?;
        let mut jailer = self
            .jailer(&config.firecracker_bin, config.mem_size_mib)
            .command(&self.layout)
            .await?;
        info!(jail = %self.config.id, uid = self.config.uid, "starting jailed Firecracker");
        let mut process = jailer
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stderr(log.try_clone()?)
            .stdout(log)
            .kill_on_drop(true)
            .spawn()
            .context("failed to spawn the jailer")?;
        let ready = async {
            let deadline = Instant::now() + SOCKET_WAIT;
            let mut bound = None;
            loop {
                if let Some(status) = process.try_wait()? {
                    bail!("the jailer ended with {status} (see console.log)");
                }
                if bound.is_none() && self.layout.host_socket.exists() {
                    // The jailer execs Firecracker, so the pid stays.
                    let pid = process.id().context("Firecracker is gone")?;
                    self.verify(pid)?;
                    self.take_back_dirs()?;
                    bound = Some(FirecrackerClient::pinned(&self.layout.host_socket, pid));
                }
                if let Some(client) = bound.take() {
                    if client.listens().await? {
                        return Ok(client);
                    }
                    bound = Some(client);
                }
                ensure!(
                    Instant::now() < deadline,
                    "the jailed Firecracker doesn't listen on its socket"
                );
                tokio::time::sleep(SOCKET_POLL).await;
            }
        }
        .await;
        match ready {
            Ok(client) => Ok((process, client)),
            Err(e) => {
                let _ = tokio::time::timeout(REAP_WAIT, process.kill()).await;
                Err(e)
            }
        }
    }

    /// The directories that are the VMM's until its socket is there, the deepest first.
    fn vmms_dirs(&self) -> Vec<PathBuf> {
        let made = ["run", "dev/net", "dev", ""].map(|d| self.layout.chroot_root.join(d));
        self.socket_dir().into_iter().chain(made).collect()
    }

    /// The socket's own directory, if it isn't one the jailer makes.
    fn socket_dir(&self) -> Option<PathBuf> {
        let named = matches!(self.config.api_socket, ApiSocket::Named(_));
        let dir = self.layout.host_socket.parent().filter(|_| named);
        dir.map(Path::to_path_buf)
    }

    /// P0-JAIL-1. Firecracker creates its socket and nothing after it, so it needs no directory it
    /// can write; with one it could fill the disk the images are on (`fsize` limits one file, not
    /// how many). It has read nothing of the guest's yet, so the paths are still what they seem.
    fn take_back_dirs(&self) -> Result<()> {
        for dir in self.vmms_dirs() {
            let meta = std::fs::symlink_metadata(&dir)
                .with_context(|| format!("stat {}", dir.display()))?;
            ensure!(meta.is_dir(), "{} is not a directory", dir.display());
            chown_to(&dir, 0, 0)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o711))?;
        }
        Ok(())
    }

    /// Whether a process may be left in it: [`reap`](Self::reap) removes the cgroup with the last.
    pub(super) fn exists(&self) -> bool {
        // An error isn't an answer, so it counts as yes.
        self.layout.cgroup_dir.try_exists().unwrap_or(true)
    }

    /// Kill whatever is in the jail and remove it. `Ok` only when no process is left: until then
    /// the data disk may still be written.
    pub(super) async fn reap(&self) -> Result<()> {
        let leaf = &self.layout.cgroup_dir;
        if leaf.exists() {
            std::fs::write(leaf.join("cgroup.kill"), "1").context("kill the jail's cgroup")?;
            let deadline = tokio::time::Instant::now() + REAP_WAIT;
            // An empty leaf can be removed, one with a process (a dying one too) can't.
            while let Err(e) = std::fs::remove_dir(leaf) {
                if e.kind() == std::io::ErrorKind::NotFound {
                    break;
                }
                ensure!(
                    tokio::time::Instant::now() < deadline,
                    "jail {} still has a process after SIGKILL: {e}",
                    self.config.id
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        in_one_go(|| {
            // An unfinished hibernate leaves the guest's memory here.
            remove_if_there(&self.next.0)?;
            remove_if_there(&self.next.1)?;
            self.snapshot_is_over();
            for chroot in self.chroots()? {
                clear::clear(&chroot)?;
            }
            Ok(())
        })
    }

    /// Where a chroot of this id may be: under each Firecracker release that ever ran. The cgroup is
    /// one for all of them, so what proves this release's empty proves the others'.
    fn chroots(&self) -> Result<Vec<PathBuf>> {
        let base = &self.config.chroot_base;
        let releases = match std::fs::read_dir(base) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            r => r.with_context(|| format!("list {}", base.display()))?,
        };
        let mut chroots = Vec::new();
        for release in releases {
            let release = release?;
            if release.file_type()?.is_dir() {
                chroots.push(release.path().join(&self.config.id));
            }
        }
        Ok(chroots)
    }
}

/// `work`, which blocks, while the runtime's other tasks go on elsewhere. Not `spawn_blocking`: a caller
/// that is dropped would leave that behind, still at work on a jail that may be another VM's by then.
/// This ends before anybody can drop the caller. A runtime of one thread, as in tests, just waits.
fn in_one_go<T>(work: impl FnOnce() -> T) -> T {
    match Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
        _ => work(),
    }
}

pub(super) fn remove_if_there(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

impl VmInstance {
    /// Kill a jailed VM. `Err` = not proven dead within [`REAP_WAIT`]: a process in the middle of an
    /// I/O that hangs doesn't die before that ends, and a `wait` for the child would last as long.
    pub(super) async fn kill_jailed(&mut self) -> Result<()> {
        if let FcHandle::Owned(process) = &mut self.handle {
            let _ = process.start_kill(); // the jail's own kill is what counts
        }
        if let Some(jail) = &self.jail {
            jail.reap().await?;
        }
        if let FcHandle::Owned(process) = &mut self.handle {
            let _ = tokio::time::timeout(COLLECT_WAIT, process.wait()).await;
        }
        Ok(())
    }

    /// [`start`](Self::start), jailed. Dropping this future (or the restore's) kills the VM without
    /// waiting for its end: call [`reap_jail`] before the disk or the address goes to anyone else.
    pub async fn start_jailed(
        id: &str,
        config: &VmConfig,
        jail: &JailConfig,
        runtime_dir: &Path,
    ) -> Result<Self> {
        Self::launch_jailed(id, config, jail, runtime_dir, None).await
    }

    /// [`restore_from_snapshot`](Self::restore_from_snapshot), jailed. The files get
    /// the VM's gid; the VM has them open until it stops.
    pub async fn restore_jailed(
        id: &str,
        config: &VmConfig,
        jail: &JailConfig,
        runtime_dir: &Path,
        snapshot_path: &Path,
        mem_file_path: &Path,
    ) -> Result<Self> {
        let from = Some((snapshot_path, mem_file_path));
        Self::launch_jailed(id, config, jail, runtime_dir, from).await
    }

    async fn launch_jailed(
        id: &str,
        config: &VmConfig,
        jail: &JailConfig,
        runtime_dir: &Path,
        from: Option<(&Path, &Path)>,
    ) -> Result<Self> {
        let vm_dir = runtime_dir.join(id);
        std::fs::create_dir_all(&vm_dir).context("failed to create VM runtime directory")?;
        let mut jail = Jail::new(jail, &config.firecracker_bin, &vm_dir)?;
        let launched = async {
            let inside = jail.stage(config, from).await?;
            let (process, client) = jail.spawn(&inside, &vm_dir).await?;
            if from.is_some() {
                // Paused: nothing of the guest's runs before its drives were looked at.
                client.load_snapshot(SNAP_IN.0, SNAP_IN.1, false).await?;
                let resumed = async {
                    if inside.data_disk_path.is_some() {
                        // It names the disk by its path in the jail, which leads to what is attached now.
                        data_drive::is_loaded(id, &client).await?;
                    }
                    client.resume_vm().await
                };
                tokio::time::timeout(RESUME_WAIT, resumed)
                    .await
                    .context("the restored VM didn't resume in time")??;
            } else {
                Self::configure(id, &inside, &client, None).await?;
                client.start().await?;
            }
            anyhow::Ok((process, client))
        }
        .await;
        let (process, client) = match launched {
            Ok(l) => l,
            // Not left half-made: the caller opens the same disk again next.
            Err(e) => {
                return Err(match jail.reap().await {
                    Ok(()) => e,
                    Err(r) => e.context(format!("and its jail could not be cleared: {r:#}")),
                });
            }
        };
        info!(id, restored = from.is_some(), "jailed VM started");
        Ok(VmInstance {
            id: id.to_string(),
            socket_path: jail.layout.host_socket.clone(),
            vsock_path: None,
            log_path: vm_dir.join("console.log"),
            handle: FcHandle::Owned(process),
            client,
            cgroup_leaf: None,
            out_of_step: AtomicBool::new(false),
            jail: Some(jail),
        })
    }

    /// [`adopt`](Self::adopt), jailed. Refused unless process `fc_pid` is still the one that
    /// started at `fc_starttime` and sits in this very jail as its uid; the caller then clears the
    /// jail with [`reap_jail`] before it boots the VM again. The jail's limits are written anew, so a
    /// release may change them. Blocks for a moment, but no other task of the runtime. **Only a VM
    /// whose guest answers:** one that is still being snapshotted has its RAM taken away.
    pub fn adopt_jailed(
        id: &str,
        firecracker_bin: &Path,
        jail: &JailConfig,
        runtime_dir: &Path,
        fc_pid: u32,
        fc_starttime: u64,
    ) -> Result<Self> {
        let vm_dir = runtime_dir.join(id);
        let mut jail = Jail::new(jail, firecracker_bin, &vm_dir)?;
        jail.verify_process(fc_pid)?;
        ensure!(
            proc_alive_at(fc_pid, fc_starttime),
            "pid {fc_pid} is not the VM's any more"
        );
        // It can't be put on a process that runs. The host's firewall counts for this one too.
        match own_sockets::stands(fc_pid) {
            Ok(true) => {}
            Ok(false) => info!(id, "adopted without P0-JAIL-6's filter: its next start has it"),
            Err(e) => warn!(id, error = %format!("{e:#}"), "can't tell an adopted VM's filters"),
        }
        in_one_go(|| jail.settle())?;
        Ok(VmInstance {
            id: id.to_string(),
            socket_path: jail.layout.host_socket.clone(),
            vsock_path: None,
            log_path: vm_dir.join("console.log"),
            handle: FcHandle::Adopted {
                fc_pid,
                fc_starttime,
            },
            client: FirecrackerClient::pinned(&jail.layout.host_socket, fc_pid),
            cgroup_leaf: None,
            out_of_step: AtomicBool::new(false),
            jail: Some(jail),
        })
    }
}

#[cfg(feature = "test-support")]
impl VmInstance {
    /// [`adopt`](Self::adopt) with a jail that nothing is checked against, for another crate's tests.
    pub fn adopt_unchecked_jail(
        id: &str,
        jail: &JailConfig,
        runtime_dir: &Path,
        fc_pid: u32,
        fc_starttime: u64,
    ) -> Result<Self> {
        let mut vm = Self::adopt(id, runtime_dir, fc_pid, fc_starttime, None);
        let vm_dir = runtime_dir.join(id);
        vm.jail = Some(Jail::new(jail, Path::new("/bin/firecracker"), &vm_dir)?);
        Ok(vm)
    }
}

/// Kill whatever runs in a jail nobody has a [`VmInstance`] for, and remove it. `Ok` once no
/// process is left (or there was no such jail): only then may the VM's disk and address be freed. Its
/// chroots go under every Firecracker release that ever ran, with what a server that died left mounted
/// in them. Never remove a chroot in another way: that would empty what is mounted, and leave files with
/// a gid that is another VM's next.
///
/// The jail is found by `parent_cgroup` and `id`. Never change a role's `parent_cgroup` while VMs
/// may run under the old one: they would look gone.
pub async fn reap_jail(
    id: &str,
    firecracker_bin: &Path,
    jail: &JailConfig,
    runtime_dir: &Path,
) -> Result<()> {
    let gone = Jail::new(jail, firecracker_bin, &runtime_dir.join(id))?
        .reap()
        .await;
    if let Err(e) = &gone {
        warn!(jail = %jail.id, error = %format!("{e:#}"), "jail not cleared");
    }
    gone
}

#[cfg(test)]
#[path = "jailed_tests.rs"]
mod tests;

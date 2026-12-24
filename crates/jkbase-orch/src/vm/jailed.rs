//! Runtime VMs under the Firecracker `jailer`: the same [`VmInstance`], started, snapshotted,
//! restored and adopted inside a chroot, as a uid of its own, with hard limits on memory, CPU and
//! processes. The role decides which VMs run so; the managed-mailbox VM does from its first boot
//! (`docs/managed-mailboxes-design.md` §3.5).
//!
//! **After the VMM starts, its chroot is the attacker's.** The jailer gives the VMM's uid the
//! chroot's root directory, so a taken-over VMM can swap anything directly below it for a symlink.
//! Hence:
//! - **P0-JAIL-1** The host stages every file before the spawn and afterwards opens, creates or
//!   renames nothing by a path inside the chroot. The snapshot files are made outside and
//!   hard-linked in, so a hibernate finds them outside again. Removing the tree doesn't follow links.
//! - **P0-JAIL-2** The API socket is the one thing the host still reaches there: each connection is
//!   checked to end at this VM's own process ([`FirecrackerClient::pinned`]).
//! - **P0-JAIL-3** Fail closed: no VM is configured before its uid and each limit were read back.
//! - **P0-JAIL-4** Death is the *cgroup's*: no process left in the leaf, not just the one we knew.
//!   A jailed VMM's command line has no host path, so nothing that searches for one finds it.

use super::{FcHandle, VmConfig, VmInstance, proc_alive_at};
use crate::firecracker::FirecrackerClient;
use crate::jailer::{JailerConfig, JailerLayout, chown_to, sanitize_id, stage_ro};
use anyhow::{Context, Result, bail, ensure};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::{Child, Command};
use tracing::{info, warn};

/// How one runtime VM is jailed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JailConfig {
    pub jailer_bin: PathBuf,
    /// Names the chroot and the cgroup leaf, `[A-Za-z0-9-]{1,64}`. Anything else is refused rather
    /// than filtered: two VMs must never share a jail.
    pub id: String,
    /// uid and gid. No two VMs that exist at the same time may share one.
    pub uid: u32,
    /// Only for jails of this kind, on the filesystem of the images and of the runtime directory.
    pub chroot_base: PathBuf,
    pub cgroup_mount: PathBuf,
    /// Only for jails of this kind, outside `jkbase.service`, so that they survive its restart.
    pub parent_cgroup: String,
    /// The guest's memory plus what the VMM itself needs. No swap on top.
    pub memory_max_bytes: u64,
    /// `cpu.max`, as `"<quota> <period>"`.
    pub cpu_max: String,
    pub pids_max: u32,
}

/// Uids below this belong to the system, to people, or to build VMs.
const FIRST_UID: u32 = 100_001;
/// How long the last process of a jail may take to go after SIGKILL.
const REAP_WAIT: Duration = Duration::from_secs(30);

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
            ),
            config: config.clone(),
            next: (vm_dir.join("next.snapshot"), vm_dir.join("next.mem")),
        })
    }

    fn limits(&self) -> [(&'static str, String); 4] {
        [
            ("memory.max", self.config.memory_max_bytes.to_string()),
            ("memory.swap.max", "0".into()),
            ("cpu.max", self.config.cpu_max.clone()),
            ("pids.max", self.config.pids_max.to_string()),
        ]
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
        }
    }

    /// Put everything the VM opens into a fresh chroot, and answer the VM's config with the paths
    /// as they are in there. A VM left in this jail is killed first.
    async fn stage(&self, config: &VmConfig, from: Option<(&Path, &Path)>) -> Result<VmConfig> {
        ensure!(
            config.vsock_cid.is_none() && config.runtime_cgroup_parent.is_none(),
            "a jailed VM has no vsock, and its cgroup is the jail's"
        );
        self.reap().await?;
        let root = &self.layout.chroot_root;
        for dir in ["drives", "snap"] {
            std::fs::create_dir_all(root.join(dir))
                .with_context(|| format!("create {dir} in the jail"))?;
        }
        // Lists other people's ids otherwise. The jailer sets the chroot's own mode.
        std::fs::set_permissions(
            &self.config.chroot_base,
            std::fs::Permissions::from_mode(0o711),
        )?;

        self.shared(&config.kernel_path, KERNEL)?;
        self.shared(&config.rootfs_path, "drives/rootfs")?;
        let metadata = match &config.metadata_image_path {
            Some(src) => Some(self.private(src, "drives/metadata", 0o400)?),
            None => None,
        };
        let layer_paths = config
            .layer_paths
            .iter()
            .enumerate()
            .map(|(i, src)| self.shared(src, &format!("drives/layer{i}")))
            .collect::<Result<_>>()?;
        let data = match &config.data_disk_path {
            Some(src) => Some(self.data_disk(src)?),
            None => None,
        };
        if let Some((snapshot, mem)) = from {
            self.private(snapshot, SNAP_IN.0, 0o400)?;
            self.private(mem, SNAP_IN.1, 0o400)?;
        }
        for (host, inside) in [(&self.next.0, SNAP_OUT.0), (&self.next.1, SNAP_OUT.1)] {
            remove_if_there(host)?;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(host)
                .with_context(|| format!("create {}", host.display()))?;
            self.private(host, inside, 0o600)?;
        }

        Ok(VmConfig {
            firecracker_bin: config.firecracker_bin.clone(),
            kernel_path: KERNEL.into(),
            rootfs_path: "drives/rootfs".into(),
            metadata_image_path: metadata,
            layer_paths,
            data_disk_path: data,
            vcpu_count: config.vcpu_count,
            mem_size_mib: config.mem_size_mib,
            tap_device: config.tap_device.clone(),
            guest_mac: config.guest_mac.clone(),
            guest_ip: config.guest_ip.clone(),
            gateway_ip: config.gateway_ip.clone(),
            vsock_cid: None,
            runtime_cgroup_parent: None,
        })
    }

    /// A read-only file other VMs use as well: it stays root's, so it has to be readable by all.
    fn shared(&self, src: &Path, inside: &str) -> Result<PathBuf> {
        let meta = std::fs::metadata(src).with_context(|| format!("stat {}", src.display()))?;
        ensure!(
            meta.is_file() && meta.mode() & 0o004 != 0,
            "{} is not a file every user can read, so a jailed VM can't",
            src.display()
        );
        ensure!(
            meta.mode() & 0o022 == 0 && meta.uid() != self.config.uid,
            "{} could be changed by a jailed VM",
            src.display()
        );
        stage_ro(src, &self.layout.chroot_root.join(inside))?;
        Ok(inside.into())
    }

    /// A file of this VM alone, which becomes its uid's.
    fn private(&self, src: &Path, inside: &str, mode: u32) -> Result<PathBuf> {
        let meta =
            std::fs::symlink_metadata(src).with_context(|| format!("stat {}", src.display()))?;
        ensure!(meta.is_file(), "{} is not a file", src.display());
        std::fs::set_permissions(src, std::fs::Permissions::from_mode(mode))?;
        chown_to(src, self.config.uid, self.config.uid)?;
        stage_ro(src, &self.layout.chroot_root.join(inside))?;
        Ok(inside.into())
    }

    /// The data disk: a node of our own for the block device it is attached as, so the device's
    /// node in `/dev` stays root's. A snapshot names the disk by this path too, so a restored VM
    /// opens what is attached *now*, with nothing to repoint.
    fn data_disk(&self, src: &Path) -> Result<PathBuf> {
        const INSIDE: &str = "drives/data";
        let meta = std::fs::metadata(src).with_context(|| format!("stat {}", src.display()))?;
        ensure!(
            meta.file_type().is_block_device(),
            "{} is not a block device",
            src.display()
        );
        let node = self.layout.chroot_root.join(INSIDE);
        let c = std::ffi::CString::new(node.as_os_str().as_encoded_bytes())?;
        // SAFETY: `c` is a NUL-terminated path that outlives the call.
        if unsafe { libc::mknod(c.as_ptr(), libc::S_IFBLK | 0o600, meta.rdev()) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("mknod {}", node.display()));
        }
        chown_to(&node, self.config.uid, self.config.uid)?;
        Ok(INSIDE.into())
    }

    /// Start the VMM and wait until it answers, jailed as asked.
    async fn spawn(&self, config: &VmConfig, vm_dir: &Path) -> Result<(Child, FirecrackerClient)> {
        let log = crate::console_log::fresh(&vm_dir.join("console.log"))
            .context("failed to create VM console log")?;
        let args = self
            .jailer(&config.firecracker_bin, config.mem_size_mib)
            .argv(&self.layout);
        info!(jail = %self.config.id, uid = self.config.uid, "starting jailed Firecracker");
        let mut process = Command::new(&self.config.jailer_bin)
            .args(args)
            .env_clear()
            .stdin(std::process::Stdio::null())
            .stderr(log.try_clone()?)
            .stdout(log)
            .kill_on_drop(true)
            .spawn()
            .context("failed to spawn the jailer")?;
        let ready = async {
            for _ in 0..100 {
                if let Some(status) = process.try_wait()? {
                    bail!("the jailer ended with {status} (see console.log)");
                }
                if self.layout.host_socket.exists() {
                    // The jailer execs Firecracker, so the pid stays.
                    let pid = process.id().context("Firecracker is gone")?;
                    self.verify(pid)?;
                    return Ok(FirecrackerClient::pinned(&self.layout.host_socket, pid));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            bail!("the jailed Firecracker's socket did not appear")
        }
        .await;
        match ready {
            Ok(client) => Ok((process, client)),
            Err(e) => {
                let _ = process.kill().await;
                Err(e)
            }
        }
    }

    /// P0-JAIL-3: what the kernel says, not what we asked for.
    fn verify(&self, pid: u32) -> Result<()> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        let uid = self.config.uid;
        ensure!(
            runs_as(&status, uid),
            "Firecracker doesn't run as uid {uid}"
        );
        let procs = std::fs::read_to_string(self.layout.cgroup_dir.join("cgroup.procs"))
            .context("read the jail's cgroup")?;
        ensure!(
            procs.lines().any(|l| l == pid.to_string()),
            "Firecracker is not in its cgroup"
        );
        for (file, want) in self.limits() {
            let got = std::fs::read_to_string(self.layout.cgroup_dir.join(file))
                .with_context(|| format!("read the jail's {file}"))?;
            ensure!(
                got.trim() == want,
                "the jail's {file} is {:?}, not {want:?}",
                got.trim()
            );
        }
        Ok(())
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
        match std::fs::remove_dir_all(&self.layout.chroot_id_dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", self.layout.chroot_id_dir.display()))
            }
            _ => Ok(()),
        }
    }

    /// Write the paused VM's state to `snapshot_dir`, `mem` before `snapshot`, so the second
    /// is there only with the memory it belongs to. The VM has to be stopped after this, whatever it answers.
    pub(super) async fn snapshot(
        &self,
        client: &FirecrackerClient,
        snapshot_dir: &Path,
    ) -> Result<()> {
        client.create_snapshot(SNAP_OUT.0, SNAP_OUT.1).await?;
        // Never an older snapshot next to this memory.
        remove_if_there(&snapshot_dir.join("snapshot"))?;
        for (from, name) in [(&self.next.1, "mem"), (&self.next.0, "snapshot")] {
            std::fs::rename(from, snapshot_dir.join(name))
                .with_context(|| format!("keep the snapshot's {name}"))?;
        }
        Ok(())
    }
}

/// All four ids (real, effective, saved, filesystem) of a `/proc/<pid>/status` are `uid`, for user
/// and group, and no supplementary group is left.
fn runs_as(status: &str, uid: u32) -> bool {
    let line = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|l| l.split_whitespace().collect::<Vec<_>>())
    };
    let uid = uid.to_string();
    let all =
        |ids: Option<Vec<&str>>| ids.is_some_and(|v| v.len() == 4 && v.iter().all(|i| *i == uid));
    all(line("Uid:"))
        && all(line("Gid:"))
        && line("Groups:").is_some_and(|g| g.iter().all(|i| *i == uid))
}

fn remove_if_there(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

impl VmInstance {
    /// [`start`](Self::start), jailed.
    pub async fn start_jailed(
        id: &str,
        config: &VmConfig,
        jail: &JailConfig,
        runtime_dir: &Path,
    ) -> Result<Self> {
        Self::launch_jailed(id, config, jail, runtime_dir, None).await
    }

    /// [`restore_from_snapshot`](Self::restore_from_snapshot), jailed. The files become the VM's
    /// uid's; the VM has them open until it stops.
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
        let jail = Jail::new(jail, &config.firecracker_bin, &vm_dir)?;
        let launched = async {
            let inside = jail.stage(config, from).await?;
            let (process, client) = jail.spawn(&inside, &vm_dir).await?;
            if from.is_some() {
                client.load_snapshot(SNAP_IN.0, SNAP_IN.1, true).await?;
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
            jail: Some(jail),
        })
    }

    /// [`adopt`](Self::adopt), jailed. Refused unless process `fc_pid` is still the one that
    /// started at `fc_starttime` and sits in this very jail, under its limits; the caller then
    /// clears the jail with [`reap_jail`] before it boots the VM again.
    pub fn adopt_jailed(
        id: &str,
        firecracker_bin: &Path,
        jail: &JailConfig,
        runtime_dir: &Path,
        fc_pid: u32,
        fc_starttime: u64,
    ) -> Result<Self> {
        let vm_dir = runtime_dir.join(id);
        let jail = Jail::new(jail, firecracker_bin, &vm_dir)?;
        jail.verify(fc_pid)?;
        ensure!(
            proc_alive_at(fc_pid, fc_starttime),
            "pid {fc_pid} is not the VM's any more"
        );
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
            jail: Some(jail),
        })
    }
}

/// Kill whatever runs in a jail nobody has a [`VmInstance`] for, and remove it. `Ok` once no
/// process is left (or there was no such jail): only then may the VM's disk and address be freed.
pub async fn reap_jail(firecracker_bin: &Path, jail: &JailConfig) -> Result<()> {
    let gone = Jail::new(jail, firecracker_bin, Path::new(""))?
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

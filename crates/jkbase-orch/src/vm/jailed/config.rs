//! What a role decides about its VMs' jails.

use crate::jailer::API_SOCKET;
use crate::uds::SUN_PATH_MAX;
use anyhow::{Result, ensure};
use std::path::PathBuf;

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
    /// Where Firecracker's API socket is. Never change it for a role while VMs of it may run: they
    /// would be reaped, not adopted.
    pub api_socket: ApiSocket,
    /// The guest's memory plus what the VMM itself needs, in whole pages.
    pub memory_max_bytes: u64,
    /// How much of it may be swapped out on top, in whole pages. Never without a bound, or a VM could
    /// fill the host's swap; 0 is none.
    pub swap_max_bytes: u64,
    /// `cpu.max`, as `"<quota> <period>"`.
    pub cpu_max: String,
    pub pids_max: u32,
    /// Whether it can be snapshotted into host RAM ([`VmInstance::snapshot_into_ram`]). Without, or
    /// while there is no RAM for it, a snapshot goes straight to the disk.
    pub ram_snapshots: bool,
}

/// Firecracker's API socket in the chroot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ApiSocket {
    /// [`API_SOCKET`].
    #[default]
    Plain,
    /// `run/<name>/firecracker.sock`, `name` being the VM's id: its command line then ends as that of a
    /// Firecracker whose socket is in the VM's runtime directory, and is found the same way.
    Named(String),
}

impl ApiSocket {
    /// Chroot-relative.
    pub fn path(&self) -> Result<String> {
        let Self::Named(name) = self else {
            return Ok(API_SOCKET.into());
        };
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '.';
        ensure!(
            name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(plain),
            "{name:?} can't name a VM's API socket"
        );
        let path = format!("run/{name}/firecracker.sock");
        // Firecracker binds it as it is; for our side see `crate::uds`.
        ensure!(
            path.len() < SUN_PATH_MAX,
            "{path:?} is too long for a socket"
        );
        Ok(path)
    }
}

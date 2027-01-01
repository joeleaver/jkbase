//! What a VM opens, put into its chroot before anything runs there.

use super::ram::RamFiles;
use super::{Jail, KERNEL, SNAP_IN, SNAP_OUT, remove_if_there};
use crate::jailer::{chown_to, stage_ro};
use crate::vm::VmConfig;
use crate::vm::data_drive::{chown, look_at, set_mode};
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

/// How a file's uid and gid are changed; the tests can't.
pub(super) type Chown<'a> = &'a dyn Fn(&File, u32, u32) -> Result<()>;

impl Jail {
    /// Put everything the VM opens into a fresh chroot, and answer the VM's config with the paths
    /// as they are in there. A VM left in this jail is killed first.
    pub(super) async fn stage(
        &mut self,
        config: &VmConfig,
        from: Option<(&Path, &Path)>,
    ) -> Result<VmConfig> {
        ensure!(
            config.vsock_cid.is_none() && config.runtime_cgroup_parent.is_none(),
            "a jailed VM has no vsock, and its cgroup is the jail's"
        );
        self.reap().await?;
        let root = self.layout.chroot_root.clone();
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
            Some(src) => Some(self.private(src, "drives/metadata", 0o440)?),
            None => None,
        };
        let layer_paths = config
            .layer_paths
            .iter()
            .enumerate()
            .map(|(i, src)| self.shared(src, &format!("drives/layer{i}")))
            .collect::<Result<_>>()?;
        let data = match &config.data_disk_path {
            Some(src) => Some(self.data_drive().seen_as(src)?),
            None => None,
        };
        if let Some((snapshot, mem)) = from {
            self.private(snapshot, SNAP_IN.0, 0o440)?;
            self.private(mem, SNAP_IN.1, 0o440)?;
        }
        for (host, inside) in [(&self.next.0, SNAP_OUT.0), (&self.next.1, SNAP_OUT.1)] {
            remove_if_there(host)?;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(host)
                .with_context(|| format!("create {}", host.display()))?;
            self.private(host, inside, 0o660)?;
        }

        if let Some(dir) = self.socket_dir() {
            // Firecracker makes its socket there; `take_back_dirs` follows.
            std::fs::create_dir_all(&dir)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            chown_to(&dir, self.config.uid, self.config.uid)?;
        }
        if self.config.ram_snapshots {
            // Before the jailer is spawned, which takes what is mounted by then along into the VMM's
            // own view of the files.
            let files = RamFiles::make(&root, self.config.uid, config.mem_size_mib)?;
            self.ram = Some(Arc::new(Mutex::new(files)));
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
    pub(super) fn shared(&self, src: &Path, inside: &str) -> Result<PathBuf> {
        let real = std::fs::canonicalize(src).with_context(|| format!("stat {}", src.display()))?;
        let file = look_at(&real)?.with_context(|| format!("{} is gone", src.display()))?;
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "{} is not a file", src.display());
        let open = opened_to_all(meta.uid(), meta.mode(), self.config.uid)
            .with_context(|| format!("share {} with a jailed VM", src.display()))?;
        if open {
            set_mode(&file, 0o444)?;
        }
        stage_ro(&real, &self.layout.chroot_root.join(inside))?;
        Ok(inside.into())
    }

    /// A file of this VM alone, opened to its gid. It stays root's, so the VMM can't change the
    /// mode of the original.
    fn private(&self, src: &Path, inside: &str, mode: u32) -> Result<PathBuf> {
        let to = self.layout.chroot_root.join(inside);
        open_to_gid(src, &to, self.config.uid, mode, &chown)?;
        Ok(inside.into())
    }
}

/// Whether a shared file has to be made readable by all first. Only root's own is: its contents are no
/// secret from a VM that boots from it, and no VM can reach the path outside its jail. An error if a VM
/// could change it, or if it isn't ours to open.
pub(super) fn opened_to_all(owner: u32, mode: u32, vmm: u32) -> Result<bool> {
    ensure!(
        mode & 0o022 == 0 && owner != vmm,
        "it could be changed by a jailed VM"
    );
    let readable = mode & 0o004 != 0;
    ensure!(
        readable || owner == 0,
        "not every user can read it, so a jailed VM can't"
    );
    Ok(!readable)
}

/// Link `src` to `to` and open it to `gid`, still root's.
pub(super) fn open_to_gid(src: &Path, to: &Path, gid: u32, mode: u32, chown: Chown) -> Result<()> {
    let file = look_at(src)?.with_context(|| format!("{} is not there", src.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "{} is not a file",
        src.display()
    );
    // Closed first: at no moment may the gid that had the file before keep it.
    set_mode(&file, 0o600)?;
    // Then the link, by which a reap finds every file that has the gid.
    stage_ro(src, to)?;
    chown(&file, 0, gid)?;
    set_mode(&file, mode)
}

#[cfg(test)]
#[path = "staging_tests.rs"]
mod tests;

//! How large a deployment asks its data disks to be: `[volumes].size` and `[database].size`, read
//! from the tree's sidecars. Shared by the deploy-time cap and the host's sizing at boot, so that
//! what a deploy was accepted for is what its VMs get.
//!
//! There is one disk per VM. The app VM's holds the servers' volumes and, co-located, the database:
//! the sizes that are set ADD UP there, for each says what its own data needs and neither is fenced
//! off from the other. A dedicated database has a disk of its own, sized by `[database].size` alone.

use super::{DATA_DISK_MIB, data_disk_image};
use crate::deployment_tree::{
    DATABASE_SIDECAR, VOLUMES_SIDECAR, deployment_has_volumes, deployment_is_dedicated,
    sidecar_size_mib,
};
use crate::vm_role::VmRole;
use std::path::Path;

const MIB: u64 = 1024 * 1024;

/// The sizes set for one data disk; `None` where the project leaves it to the platform.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskAsk {
    pub volumes_mib: Option<u64>,
    pub database_mib: Option<u64>,
}

impl DiskAsk {
    /// What `tree` asks of the app VM's disk, which `holds_db` when the database is co-located.
    /// A `[volumes].size` without a volume (only a hand-made tree has that) asks for nothing.
    pub fn of_app(tree: &Path, holds_db: bool) -> Self {
        Self {
            volumes_mib: sidecar_size_mib(tree, VOLUMES_SIDECAR)
                .filter(|_| deployment_has_volumes(tree)),
            database_mib: holds_db
                .then(|| sidecar_size_mib(tree, DATABASE_SIDECAR))
                .flatten(),
        }
    }

    /// What `tree` asks of a dedicated database VM's disk.
    pub fn of_db(tree: &Path) -> Self {
        Self {
            volumes_mib: None,
            database_mib: sidecar_size_mib(tree, DATABASE_SIDECAR),
        }
    }

    /// The disk's size in all, never below the platform's default.
    pub fn mib(&self) -> u64 {
        self.volumes_mib
            .unwrap_or(0)
            .saturating_add(self.database_mib.unwrap_or(0))
            .max(DATA_DISK_MIB)
    }

    /// What the disk of the project's `role` VM still lacks of this: all of it while there is no
    /// disk, nothing once it is as large (a disk never shrinks).
    pub fn missing_bytes(&self, data_dir: &Path, project_id: &str, role: VmRole) -> u64 {
        self.mib()
            .saturating_mul(MIB)
            .saturating_sub(disk_len(data_dir, project_id, role))
    }
}

/// The full size of the data disk of the project's `role` VM; 0 without one.
pub fn disk_len(data_dir: &Path, project_id: &str, role: VmRole) -> u64 {
    std::fs::metadata(data_disk_image(data_dir, project_id, role))
        .ok()
        .filter(|md| md.is_file())
        .map_or(0, |md| md.len())
}

/// What a deploy that sets `[volumes].size` would add to the project's data disks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskGrowth {
    /// What is asked of the app VM's disk.
    pub app: DiskAsk,
    pub app_bytes: u64,
    /// A dedicated database's disk, as far as it isn't there yet: the two must fit together, or
    /// the volumes would take the room the database asked for.
    pub database_bytes: u64,
}

impl DiskGrowth {
    /// `None` when `tree` doesn't set `[volumes].size`, or the disk is that large already. Then
    /// nothing is asked for that a cap could refuse: a `[database].size` alone is cut to the room
    /// there is at boot, as it always was.
    pub fn of_deploy(data_dir: &Path, project_id: &str, tree: &Path) -> Option<Self> {
        let dedicated = deployment_is_dedicated(tree);
        let app = DiskAsk::of_app(tree, !dedicated);
        app.volumes_mib?;
        let app_bytes = app.missing_bytes(data_dir, project_id, VmRole::App);
        if app_bytes == 0 {
            return None;
        }
        let database_bytes = match dedicated {
            true => DiskAsk::of_db(tree).missing_bytes(data_dir, project_id, VmRole::Db),
            false => 0,
        };
        Some(Self {
            app,
            app_bytes,
            database_bytes,
        })
    }

    pub fn bytes(&self) -> u64 {
        self.app_bytes.saturating_add(self.database_bytes)
    }
}

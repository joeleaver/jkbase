//! How large a VM's metadata image (`content-images/{vm}.ext4`) will be. One formula for who builds
//! the image and for the deploy-time storage cap, which has to know its size before it is written:
//! the image and the data disk come out of the same quota.

use std::path::Path;

/// Free space a metadata image gets on top of its content.
pub const HEADROOM_MIB: u64 = 8;

/// For what the host adds to the staged tree: device map, reach facts, secrets, a sidecar for each
/// function without one, manifests written again. An estimate; past it, a disk that was to fill the quota ends a little short.
const HOST_FILES_KIB: u64 = 1024;

const BLOCK: u64 = 4096;

/// A shorter link is kept in its inode and takes no block.
const LINK_IN_INODE: u64 = 60;

/// The size of a read-only ext4 for content that takes `content_kib` (as `du -sk` counts it): 50%
/// ext4 metadata slack and `headroom_mib` on top, floored at 1 MiB. `None` on overflow.
pub fn ro_ext4_size_for_kib(content_kib: u64, headroom_mib: u64) -> Option<u64> {
    content_kib
        .checked_add(content_kib / 2)
        .and_then(|k| k.checked_add(headroom_mib.checked_mul(1024)?))
        .and_then(|k| k.max(1024).checked_mul(1024))
}

/// At least the size of the app VM's image of deployment `tree`: all of it but the layers, which
/// attach as drives.
pub fn app_image_bytes(tree: &Path) -> u64 {
    image_bytes(blocks_under(tree, Some("_layers")))
}

/// The same for a dedicated database VM's image, which holds the database's inputs alone.
pub fn db_image_bytes(tree: &Path) -> u64 {
    let json = std::fs::symlink_metadata(tree.join(crate::deployment_tree::DATABASE_SIDECAR));
    let json = json.map_or(0, |md| md.len()).div_ceil(BLOCK);
    image_bytes(blocks_under(&tree.join("_database"), None).saturating_add(json))
}

fn image_bytes(blocks: u64) -> u64 {
    let kib = blocks.saturating_mul(BLOCK / 1024);
    ro_ext4_size_for_kib(kib.saturating_add(HOST_FILES_KIB), HEADROOM_MIB).unwrap_or(u64::MAX)
}

/// The blocks a copy of `dir` takes, rounded up: each file's or long link's own, and a directory's
/// entries at half-full blocks. Links are never followed.
fn blocks_under(dir: &Path, skip_top: Option<&str>) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let (mut blocks, mut names) = (1u64, 0u64);
    for entry in entries.flatten() {
        let name = entry.file_name();
        if skip_top.is_some_and(|skip| name == skip) {
            continue;
        }
        names = names.saturating_add(name.len() as u64 + 16);
        let Ok(md) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        blocks = blocks.saturating_add(match md.is_dir() {
            true => blocks_under(&entry.path(), None),
            false if md.is_symlink() && md.len() < LINK_IN_INODE => 0,
            false => md.len().div_ceil(BLOCK),
        });
    }
    blocks.saturating_add(names.saturating_mul(2) / BLOCK)
}

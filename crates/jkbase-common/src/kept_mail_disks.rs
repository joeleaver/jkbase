//! The mail disks a restore replaced, and the copies upgrades had made of them: kept under another name in
//! the project's `disk-restore/` (docs/managed-mailboxes-design.md §7). They are the platform's doing, so
//! they aren't billed, but they count in the project's quota and in what the host has promised.

use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Of the data dir: a directory for each project, of the disks `restore-disk` replaced.
pub const ROOT: &str = "disk-restore";
/// Before the id of the mailboxes they are of.
pub const PREFIX: &str = "mail-replaced-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptDisk {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub allocated: u64,
    /// Another name of the same file is a file of its own only once.
    pub file: (u64, u64),
}

/// `project`'s, by name.
pub fn list(data_dir: &Path, project: &str) -> std::io::Result<Vec<KeptDisk>> {
    in_dir(&data_dir.join(ROOT).join(project))
}

/// Every project's.
pub fn all(data_dir: &Path) -> std::io::Result<Vec<KeptDisk>> {
    let mut out = Vec::new();
    for own in entries(&data_dir.join(ROOT))? {
        out.extend(in_dir(&own)?);
    }
    Ok(out)
}

fn entries(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.map(|e| Ok(e?.path())).collect(),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(Vec::new())
        }
        Err(e) => Err(e),
    }
}

fn in_dir(own: &Path) -> std::io::Result<Vec<KeptDisk>> {
    let mut out = Vec::new();
    for path in entries(own)? {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let name = name.into_owned();
        if !name.starts_with(PREFIX) {
            continue;
        }
        let md = match std::fs::symlink_metadata(&path) {
            Ok(md) if md.is_file() => md,
            Ok(_) => continue,
            // Given up meanwhile.
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        out.push(KeptDisk {
            path,
            name,
            size: md.len(),
            allocated: md.blocks().saturating_mul(512),
            file: (md.dev(), md.ino()),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

//! The mark beside a disk that was put back: which copy it is of, and so from when its data is.
//!
//! **It holds only for the very file it was written for**, by inode and birth time (an inode number
//! alone is given out again at once), and the project's generation. So it needs no upkeep: a disk
//! replaced or made anew by anybody makes it void. A file and not a table of the control store: a
//! server from before it refuses to copy a store with a table it doesn't know.

use super::super::restore::install::write_durable;
use super::place::Places;
use anyhow::{Context, Result};
use jkbase_control::store::Store;
use jkbase_mail_disk::FileIs;
use serde::{Deserialize, Serialize};
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::Path;

/// Its name, in the project's directory.
pub(super) const MARK: &str = "restored.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mark {
    generation: String,
    item: String,
    /// The copy's record, by name.
    pub(crate) record: String,
    /// When the copy was taken: how old the data on the disk was when it was put back.
    pub(crate) taken_unix: u64,
    pub(crate) restored_unix: u64,
    file: Option<FileIs>,
}

/// What a mark is made of besides the file.
pub(super) struct Of<'a> {
    pub(super) generation: &'a str,
    pub(super) item: String,
    pub(super) record: &'a str,
    pub(super) taken_unix: u64,
    pub(super) now: u64,
}

impl Mark {
    pub(super) fn new(of: Of<'_>, image: &Metadata) -> Self {
        Self {
            generation: of.generation.into(),
            item: of.item,
            record: of.record.into(),
            taken_unix: of.taken_unix,
            restored_unix: of.now,
            file: FileIs::of(image),
        }
    }

    pub(super) fn write(&self, path: &Path) -> Result<()> {
        write_durable(path, &serde_json::to_string(self)?)
    }
}

/// Whether the disk `project` has now is one that `restore-disk` put there, and of which copy: what
/// was on the disk then is back, as it was at [`Mark::taken_unix`]. `None` if there is any doubt.
pub(crate) fn restored(data: &Path, control: &Store, project: &str) -> Result<Option<Mark>> {
    let p = Places::of(data, project)?;
    let text = match std::fs::read_to_string(&p.mark) {
        Ok(t) => t,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {
            return Ok(None);
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", p.mark.display())),
    };
    let live = match p.live.symlink_metadata() {
        Ok(md) if md.is_file() => FileIs::of(&md),
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| p.live.display().to_string()),
    };
    let Ok(mark) = serde_json::from_str::<Mark>(&text) else {
        return Ok(None);
    };
    let holds = live.is_some()
        && mark.file == live
        && control.project_generation(project)?.as_ref() == Some(&mark.generation);
    Ok(holds.then_some(mark))
}

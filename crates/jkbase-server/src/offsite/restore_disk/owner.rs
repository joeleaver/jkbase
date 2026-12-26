//! Whose a project's directory in `disk-restore` is.
//!
//! **An id is a name anybody can take once its project is deleted, and the directory outlives that**
//! if the server that deleted the project is one from before it, which doesn't know it. So the
//! project's generation is written into it, durably, before the first disk is kept there, and what
//! is in it is only ever that generation's (P0-RST-1):
//!
//! - Of another generation: nobody's any more. It goes at the server's next start, or before
//!   anything is kept for the project there is now; the record last, so that one cut off goes on.
//! - No record, or none that can be read, and no disk: a run was cut off before it wrote one.
//! - No such record, yet a disk: no run leaves that. Whose it is can't be told, so it is neither
//!   deleted, as it may be all that is left of the present project's, nor named as its.

use super::super::restore::install::{remove_file, remove_tree, sync_dir, write_durable};
use super::mark::MARK;
use super::place::ROOT;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::Path;
use tracing::{info, warn};

const RECORD: &str = "owner.json";
/// All there can be besides disks: these, and each while it is written.
const NO_DISKS: [&str; 4] = [RECORD, "owner.tmp", MARK, "restored.tmp"];

#[derive(Serialize, Deserialize)]
struct Owner {
    project: String,
    generation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Whose {
    /// Not there, or no disk in it and no record.
    Nobodys,
    /// The project's there is now.
    Theirs,
    /// Of a deleted project of that name.
    Formers,
    Unknown,
}

fn names(own: &Path) -> Result<Vec<String>> {
    let entries = match std::fs::read_dir(own) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        d => d.with_context(|| own.display().to_string())?,
    };
    entries
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// Whose `own` is, the directory of `project`, which is of `generation` now.
pub(super) fn whose(own: &Path, project: &str, generation: &str) -> Result<Whose> {
    let record = std::fs::read(own.join(RECORD)).ok();
    let record = record.and_then(|b| serde_json::from_slice::<Owner>(&b).ok());
    Ok(match record {
        Some(o) if o.project == project && o.generation == generation => Whose::Theirs,
        Some(o) if o.project == project && !o.generation.is_empty() => Whose::Formers,
        _ if names(own)?.iter().all(|n| NO_DISKS.contains(&n.as_str())) => Whose::Nobodys,
        _ => Whose::Unknown,
    })
}

/// Make sure that nothing in `own` is of another than `project` in `generation`.
pub(super) fn claim(own: &Path, project: &str, generation: &str) -> Result<()> {
    match whose(own, project, generation)? {
        Whose::Nobodys | Whose::Theirs => Ok(()),
        Whose::Formers => empty(own),
        Whose::Unknown => bail!("{}. Then run this again", unknown(own)),
    }
}

pub(super) fn unknown(own: &Path) -> String {
    format!(
        "{} holds something, and no record that can be read of whose it is: it may be the disk of a \
         deleted project of this name. Give it to nobody, and move it out of there",
        own.display()
    )
}

/// Say durably in `own` whose it is: before a disk is.
pub(super) fn record(own: &Path, project: &str, generation: &str) -> Result<()> {
    let owner = Owner {
        project: project.into(),
        generation: generation.into(),
    };
    write_durable(&own.join(RECORD), &serde_json::to_string(&owner)?)
}

/// Remove `own` if there is nothing in it but whose it is.
pub(super) fn drop_if_bare(own: &Path) -> Result<()> {
    remove_file(&own.join("owner.tmp"))?;
    let names = names(own)?;
    match own.symlink_metadata() {
        Ok(_) if names.iter().all(|n| n == RECORD) => empty(own),
        _ => Ok(()),
    }
}

/// Remove `own`, the record after all else is surely gone: a disk never stays without it.
fn empty(own: &Path) -> Result<()> {
    for name in names(own)?.iter().filter(|n| *n != RECORD) {
        let path = own.join(name);
        match path.symlink_metadata() {
            Ok(md) if md.is_dir() => remove_tree(&path)?,
            _ => remove_file(&path)?,
        }
    }
    sync_dir(own)?;
    remove_file(&own.join(RECORD))?;
    std::fs::remove_dir(own).with_context(|| format!("removing {}", own.display()))
}

/// At the server's start: remove what is of a former generation of a project there is.
/// `generation_of` a project it can't tell of says nothing, so then nothing goes.
pub(crate) fn reap_former(data: &Path, generation_of: impl Fn(&str) -> Result<Option<String>>) {
    let Ok(entries) = std::fs::read_dir(data.join(ROOT)) else {
        return;
    };
    let entries: Vec<_> = entries.flatten().collect();
    for entry in entries {
        let (own, id) = (entry.path(), entry.file_name());
        let id = id.to_string_lossy();
        let done = generation_of(&id).and_then(|now| {
            let Some(now) = now else { return Ok(()) };
            match whose(&own, &id, &now)? {
                Whose::Nobodys | Whose::Theirs => {}
                Whose::Formers => {
                    empty(&own)?;
                    info!(project = %id, artifact = ROOT, "reaped a former project's");
                }
                Whose::Unknown => warn!(project = %id, "{}", unknown(&own)),
            }
            Ok(())
        });
        if let Err(e) = done {
            warn!(project = %id, error = %format!("{e:#}"), "left what is in disk-restore as it is");
        }
    }
}

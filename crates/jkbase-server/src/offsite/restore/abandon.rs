//! Ending a restore that can't be finished: its project was deleted meanwhile, the copy is no
//! longer good, or what it put in place broke. Without this its marker would stay up for good,
//! and stop every other restore and the slow tier's provider check.
//!
//! The live store, and the replaced one, stay as they are. What a finished restore would have
//! done for others is still done: the replaced store's off-host files are counted, for the owner
//! it had then, whether or not the project still exists (P0-LED). Slow-tier copies it took off
//! the delete queue that no index names are queued again by the provider check, which runs once
//! the marker is gone.

use super::super::files_ledger::drained_total;
use super::super::files_send::Incarnation;
use super::install::{self, Named, Places, contained};
use crate::objectstore_service::is_valid_project_id;
use anyhow::{Context, Result, ensure};
use jkbase_control::store::Store;
use jkbase_objectstore::ObjectStore;
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(crate) struct Abandoned {
    pub(crate) record: String,
    /// It had already put the restored store in place.
    pub(crate) exchanged: bool,
    pub(crate) replaced: Option<PathBuf>,
}

/// End the unfinished restore of `project`. Safe to repeat after a crash: the marker goes only
/// once the files are counted, and what is left after it is staging, which holds nothing live.
pub(crate) async fn abandon(
    control: &Store,
    data_dir: &Path,
    project: &str,
    now: u64,
) -> Result<Abandoned> {
    ensure!(
        is_valid_project_id(project),
        "{project:?} is not a project id"
    );
    let p = Places::of(data_dir, project);
    let m = p.marker()?.context("no restore is unfinished")?;
    ensure!(
        m.project == project,
        "the unfinished restore is of project {}, not {project}",
        m.project
    );
    p.make()?;
    let (aside, root) = (p.aside(&m), p.staging.join("root"));
    let waiting = install::stamp_of(&aside)?.as_deref() == Some(m.nonce.as_str());
    // The exchange takes the staged root out of staging first, so either place holding it means
    // nothing live has moved.
    let exchanged = !waiting && !root.exists();
    if waiting {
        // One rename: a half-deleted root there would pass for a replaced store.
        install::remove_tree(&root)?;
        std::fs::rename(&aside, &root)?;
        install::sync_dir(&p.staging)?;
    }
    if exchanged {
        // Unread, the live index vouches for nothing, and more is counted.
        let was = m.incarnation();
        let (kept, total) = named(control, &p.live, &was).await.unwrap_or_default();
        install::count(control, &p, &m, &was, kept, now).await?;
        // After the tail (P0-LED-1). Left at the replaced store's, it would be counted again by the
        // next restore that has to go by a bound. Nothing to set for a project that is gone.
        if let Some((bytes, files)) = total {
            control.set_backup_named(&was.id, &was.generation, bytes, files)?;
        }
    }
    p.lower_marker()?;
    if p.swapped(&m)? {
        install::remove_file(&p.live.join(install::STAMP))?;
    }
    install::remove_tree(&p.staging)?;
    Ok(Abandoned {
        record: m.record,
        exchanged,
        replaced: Some(aside).filter(|d| exchanged && d.exists()),
    })
}

/// What the store at `live` names off-host: which files, and the total to set for `inc`, its
/// outbox handed over first. The server may have run on it since the exchange.
async fn named(
    control: &Store,
    live: &Path,
    inc: &Incarnation,
) -> Result<(Named, Option<(u64, u64)>)> {
    let kept = Named::by(live).await?;
    let (control, root, inc) = (control.clone(), live.to_path_buf(), inc.clone());
    let total =
        contained(async move { drained_total(&control, &ObjectStore::open(root)?, &inc).await });
    Ok((kept, total.await?.0))
}

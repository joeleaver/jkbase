//! `jkbase-server restore-control`: after the whole server is lost, put its control store
//! (projects, owners, keys, the catalogue of copies) back on a new machine from an off-host copy,
//! with only the recovery key. Procedure: `docs/restore-control.md`.
//!
//! 1. **List** ([`copies`]) what the provider holds; there is no catalogue to ask.
//! 2. **Fetch** the one chosen into staging and check it ([`fetch`]): it opens with the recovery
//!    key, is whole, is a control store, and was taken when it was uploaded. A copy that fails is
//!    an error, never a reason to take an older one unasked (P0-RSTC-1).
//! 3. **Move it to this machine**, still in staging ([`Store::move_to_new_host`]): every data key
//!    wrapped again under this machine's host key, then read back from disk and compared.
//! 4. **Guard what isn't restored yet.** The projects' object stores are lost too. The [`hold`]
//!    keeps the slow tier from deleting copies no index names now, and each project that had an
//!    index gets an empty one numbered past all the lost one's copies: numbered from zero, a
//!    confirmation of an old copy would pass for one of the new index, and free local files no
//!    backup names (P0-RSTC-3).
//! 5. **Set aside what is on this disk of any other project** ([`disk`]), if a store is replaced.
//! 6. **Install** ([`install`]).
//!
//! An error before the last step takes 4 and 5 back; a crash leaves them to the next run.
//!
//! **What the recovery key proves.** Copies are sealed *to* public keys, which are no secret: the
//! envelope shows that nothing was changed since it was sealed, not who sealed it. Whoever has
//! the bucket's write key and the public keys can make a copy that passes every check here. So ids
//! in it are checked before they become paths, what it says is escaped before it is printed, and
//! the operator is told what the copy says and asked before anything outside staging is written.

pub(crate) mod cli;
mod copies;
mod disk;
mod fetch;
pub(crate) mod hold;
mod install;
mod interrupt;
#[cfg(test)]
mod tests;

use super::restore::SEQ_MARGIN;
use super::restore::install::{check_owner, contained, remove_file, remove_tree, sync_dir};
use super::restore::pick::{copies as files_copies, highest_seq};
use super::restore::room::{Free, Room};
use super::restore::slow;
use crate::objectstore_service::is_valid_project_id;
use anyhow::{Context, Result, anyhow, bail, ensure};
use copies::ControlCopy;
use disk::Stranger;
use fetch::{check_age, host_key};
use futures_util::FutureExt;
use interrupt::Interrupt;
use jkbase_backup::ItemKind;
use jkbase_control::store::{
    MovedToNewHost, SnapshotFacts, Store, inspect_snapshot, project_generations,
};
use jkbase_objectstore::ObjectStore;
use jkbase_s3::S3Client;
use jkbase_seal::{HostKey, Identity};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::os::unix::fs::DirBuilderExt;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use tracing::info;

/// Staging, in the data dir: a rename puts the store in place.
const STAGING: &str = "control-restore";

pub(crate) struct Request<'a> {
    pub(crate) data_dir: &'a Path,
    /// The bucket the copy is in.
    pub(crate) s3: &'a S3Client,
    pub(crate) copy: &'a ControlCopy,
    /// Made if there is none.
    pub(crate) host_key_file: &'a Path,
    /// Go on though a control store is there, keeping it.
    pub(crate) replace: bool,
    /// Set every project's files on this disk aside, without asking the store there whose they are.
    pub(crate) set_all_aside: bool,
    /// Take a copy whose own date doesn't match its upload, or that has none.
    pub(crate) accept_age: bool,
    pub(crate) now: u64,
    /// Asked with what the copy says of itself and the projects whose files here are to be set
    /// aside, before anything outside staging is written.
    pub(crate) confirm: &'a dyn Fn(&SnapshotFacts, &[String]) -> Result<()>,
    pub(crate) disk: &'a dyn Fn(&Path) -> Result<Free>,
    pub(crate) interrupt: &'a Interrupt,
    /// Called after each step with the data dir: tests crash there, or meddle.
    #[cfg(test)]
    pub(crate) after: &'a dyn Fn(Step) -> Result<()>,
}

/// The steps a crash can fall between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Fetched,
    /// The data keys are wrapped for this host, whose key file exists; still in staging.
    Moved,
    /// The slow tier's hold is up, other projects' files are aside, the empty indexes are made.
    Guarded,
    /// The old store has its second name.
    Kept,
    Installed,
}

impl Request<'_> {
    fn done(&self, _step: Step) -> Result<()> {
        #[cfg(test)]
        (self.after)(_step)?;
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct Report {
    pub(crate) facts: SnapshotFacts,
    pub(crate) moved: MovedToNewHost,
    /// The host key was made now.
    pub(crate) host_key_made: bool,
    /// Projects with a managed-database copy off-host, and with a copy of their files.
    pub(crate) databases: Vec<String>,
    pub(crate) files: Vec<String>,
    /// Where the control store that was here is now.
    pub(crate) replaced: Option<PathBuf>,
    /// Where other projects' files are now, those an earlier run set aside included.
    pub(crate) set_aside: Vec<PathBuf>,
}

/// Each project's generation, by id.
type Generations = HashMap<String, Option<String>>;

/// What a run has done outside staging, short of replacing the store.
#[derive(Default)]
struct Outside {
    /// This run put the hold up.
    hold_raised: bool,
    placing: disk::Placing,
}

/// Restore `req.copy`. On an error the live control store and the projects' files are as they
/// were, or the error says what isn't; running it again starts over, and takes the host key an
/// earlier run made.
pub(crate) async fn restore(req: Request<'_>, recovery: Identity) -> Result<Report> {
    let data = req.data_dir;
    let dir = File::open(data).with_context(|| format!("data dir {}", data.display()))?;
    check_owner(data)?;
    let _alone = install::lock(dir, "another restore-control is running on this data dir")?;
    // First of all: a crashed run's holds every secret of the platform.
    let staging = data.join(STAGING);
    remove_tree(&staging)?;
    let old = install::existing(data, req.replace)?;

    req.interrupt.staging(&staging);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging)
        .with_context(|| format!("creating {}", staging.display()))?;
    let staged = staging.join(install::LIVE);
    let mut outside = Outside::default();
    // A forged database that passes every check can still break its reader, anywhere.
    let run = stage_and_install(&req, recovery, &staged, old.as_ref(), &mut outside);
    let done = AssertUnwindSafe(run)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "a database broke its reader: it is damaged or forged"
            ))
        });
    let done = done.map_err(|e| {
        let in_place = !staged.exists() || (old.is_none() && data.join(install::LIVE).exists());
        match give_up(data, &mut outside, in_place) {
            Some(left) => e.context(left),
            None => e,
        }
    });
    let cleaned = remove_tree(&staging);
    req.interrupt.idle();
    let report = done?;
    cleaned?;
    Ok(report)
}

/// After an error, take back what was done outside staging, unless a control store went live
/// since (`in_place`): then the files belong with that. Returns what is left to know.
fn give_up(data: &Path, outside: &mut Outside, in_place: bool) -> Option<String> {
    let hold = hold::path(&data.join("objectstore"));
    let mut left = Vec::new();
    if in_place {
        left.push("a control store is in place, but the restore didn't end well".to_string());
    } else {
        match outside.placing.undo() {
            // No longer needed: whatever index was here is again.
            Ok(()) if outside.hold_raised => {
                if let Err(e) = remove_file(&hold) {
                    left.push(format!("{e:#}"));
                }
            }
            Ok(()) => {}
            Err(e) => left.push(format!("{e:#}")),
        }
    }
    if hold.symlink_metadata().is_ok() {
        left.push(format!(
            "{} is there and keeps the slow tier from deleting anything: \
             if you give up on this restore, remove it",
            hold.display()
        ));
    }
    (!left.is_empty()).then(|| left.join("; "))
}

async fn stage_and_install(
    req: &Request<'_>,
    recovery: Identity,
    staged: &Path,
    old: Option<&install::Existing>,
    outside: &mut Outside,
) -> Result<Report> {
    let data = req.data_dir;
    let staging = staged.parent().context("staging has no parent")?;
    let was = whose(req, staging, old).await?;
    let recovery = fetch::fetch(req, recovery, staged).await?;
    req.done(Step::Fetched)?;
    let path = staged.to_path_buf();
    let (facts, now) = contained(async move {
        let facts = inspect_snapshot(&path)?;
        Ok((facts, project_generations(&path)?))
    })
    .await
    .context("that copy is not a usable control store")?;
    if !req.accept_age {
        check_age(&facts, req.copy.uploaded_unix)?;
    }
    let stays = disk::same_projects(&was, &now);
    let strangers = disk::strangers(data, &stays, staging).await?;
    (req.confirm)(&facts, &ids(&strangers))?;

    let mut host_key_made = false;
    let host = || {
        let (key, made) = host_key(req.host_key_file)?;
        host_key_made = made;
        Ok(key)
    };
    let store = Store::open(staged)?;
    let projects = store.list_projects()?;
    // They become directory names, here and in the server.
    for p in &projects {
        ensure!(
            is_valid_project_id(&p.id),
            "the copy has a project {:?}, which is no project id",
            p.id
        );
    }
    let moved = store.move_to_new_host(&recovery, host)?;
    drop(store);
    req.done(Step::Moved)?;
    // From the files, as the server will read them.
    let store = Store::open(staged)?;
    let host = HostKey::load(req.host_key_file)
        .with_context(|| format!("host key {}", req.host_key_file.display()))?;
    let checked = store
        .verify_host_wrappings(&recovery, &host)
        .context("checking the data keys under this machine's host key")?;
    ensure!(
        checked as u64 == facts.data_keys,
        "{checked} data keys of {} are in the restored store",
        facts.data_keys
    );
    drop((recovery, host));
    info!(keys = checked, "every data key opens with this host's key");

    let (mut databases, mut files) = (Vec::new(), Vec::new());
    for p in &projects {
        if has_database_copy(&store, &p.id)? {
            databases.push(p.id.clone());
        }
        if !files_copies(&store, &p.id)?.is_empty() {
            files.push(p.id.clone());
        }
    }
    let ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
    req.interrupt.placing();
    guard(req, &store, &ids, &strangers, staging, outside).await?;
    // Closed: the file is what goes live.
    drop(store);
    req.done(Step::Guarded)?;

    let replaced = old
        .map(|lock| install::keep(data, lock, req.now))
        .transpose()?;
    req.done(Step::Kept)?;
    install::install(data, staged, old.is_some())?;
    req.done(Step::Installed)?;
    Ok(Report {
        facts,
        moved,
        host_key_made,
        databases,
        files,
        replaced,
        set_aside: disk::set_aside(data)?,
    })
}

/// The projects whose files are on this disk, by the store being replaced. None if there is no
/// store, or everything is to be set aside unasked.
async fn whose(
    req: &Request<'_>,
    staging: &Path,
    old: Option<&install::Existing>,
) -> Result<Generations> {
    if req.set_all_aside {
        return Ok(Generations::new());
    }
    let Some(old) = old else {
        let unknown = disk::strangers(req.data_dir, &HashSet::new(), staging).await?;
        ensure!(
            unknown.is_empty(),
            "there are files of projects on this disk ({}), but no control store to say which \
             projects those were. Add --set-all-aside to have them moved out of the way",
            ids(&unknown).join(", ")
        );
        return Ok(Generations::new());
    };
    // A copy: a crash leaves a store that opening repairs, and the old one is kept as it is.
    let copy = staging.join("replaced");
    let room = Room::new(req.disk, staging)?;
    room.ensure(room.to_fetch(old.len()?, 0))?;
    old.copy_to(&copy)?;
    let path = copy.clone();
    let read = contained(async move { project_generations(&path) }).await;
    remove_file(&copy)?;
    match read {
        Ok(g) => Ok(g),
        Err(e) => bail!(
            "the control store that is here can't be read, so nothing says whose the files on this \
             disk are. Add --set-all-aside to have every project's moved out of the way ({e:#})"
        ),
    }
}

fn ids(of: &[Stranger]) -> Vec<String> {
    let mut ids: Vec<_> = of.iter().map(|s| s.project.clone()).collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Everything the restored store needs around it before it goes live (module docs, 4 and 5).
async fn guard(
    req: &Request<'_>,
    store: &Store,
    projects: &[&str],
    strangers: &[Stranger],
    staging: &Path,
    outside: &mut Outside,
) -> Result<()> {
    let data = req.data_dir;
    let objectstore = data.join("objectstore");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&objectstore)?;
    sync_dir(data)?;
    outside.hold_raised = hold::raise(&objectstore)?;

    let goes = |live: &Path| strangers.iter().any(|s| data.join(&s.path) == live);
    let new_roots = staging.join("objectstore");
    std::fs::create_dir(&new_roots)?;
    let mut placed = Vec::new();
    for id in projects {
        let live = objectstore.join(id);
        if !goes(&live) && live.symlink_metadata().is_ok() {
            settle_index(store, live, id).await?;
        } else if number_index(store, new_roots.join(id), id).await? {
            sync_dir(&new_roots.join(id))?;
            placed.push((new_roots.join(id), live));
        }
    }
    outside.placing.set_aside(data, strangers, req.now)?;
    for (from, to) in placed {
        outside.placing.rename(from, to)?;
    }
    outside.placing.sync()?;
    sync_dir(&objectstore)
}

fn has_database_copy(control: &Store, project: &str) -> Result<bool> {
    for (id, item) in control.list_backup_items(project)? {
        if item.kind == ItemKind::Database && !control.list_backup_copies(&id)?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Number the index at `root` past every one `project` had, making it if there is none; false if
/// it never had any, and nothing was done.
async fn number_index(control: &Store, root: PathBuf, project: &str) -> Result<bool> {
    let seen = highest_seq(control, project)?;
    if seen == 0 {
        return Ok(false);
    }
    let past = seen
        .checked_add(SEQ_MARGIN)
        .context("sequence numbers exhausted")?;
    contained(async move { Ok(ObjectStore::open(root)?.bump_seq_past(past).await?) })
        .await
        .with_context(|| format!("numbering project {project}'s index"))?;
    Ok(true)
}

/// `project`'s own store is still at `root`: its index goes on, and what it names in the slow tier
/// leaves the restored delete queue. After `restore-files`, that queue is older than the index.
async fn settle_index(control: &Store, root: PathBuf, project: &str) -> Result<()> {
    let damaged = || {
        format!(
            "project {project}'s index can't be read. If it is damaged, move the directory {} \
             somewhere else and run this again",
            root.display()
        )
    };
    let live = root.clone();
    let names = contained(async move { slow::live_names(&ObjectStore::open(live)?).await })
        .await
        .with_context(damaged)?;
    slow::keep(control, &names)?;
    number_index(control, root.clone(), project)
        .await
        .with_context(damaged)?;
    Ok(())
}

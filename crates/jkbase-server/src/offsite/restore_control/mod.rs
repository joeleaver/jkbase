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
//! 4. **Number what isn't restored yet.** The projects' object stores are lost too. Each project
//!    that had an index gets an empty one numbered past all the lost one's copies: numbered from
//!    zero, a confirmation of an old copy would pass for one of the new index, and free local files
//!    no backup names (P0-RSTC-3).
//! 5. **Set aside what is on this disk of any other project** ([`disk`]), if a store is replaced.
//! 6. **Install** ([`install`]).
//!
//! Before all of it the [`hold`] goes up, which keeps a server here from deleting the slow-tier
//! copies no index names now. It stays, however the run ends. An error before the last step takes 4
//! and 5 back; a crash leaves them to the next run. [`machine`] records what the run has done and
//! [`ending`] says it.
//!
//! **What the recovery key proves.** Copies are sealed *to* public keys, which are no secret: the
//! envelope shows that nothing was changed since it was sealed, not who sealed it. Whoever has
//! the bucket's write key and the public keys can make a copy that passes every check here. So ids
//! in it are checked before they become paths, what it says is escaped before it is printed, and
//! the operator is told what the copy says and asked before anything outside staging is written.

pub(crate) mod cli;
mod copies;
mod disk;
mod ending;
mod fetch;
pub(crate) mod hold;
mod install;
mod machine;
#[cfg(test)]
mod tests;

use super::restore::SEQ_MARGIN;
use super::restore::install::{contained, remove_file, sync_dir};
use super::restore::pick::{copies as files_copies, highest_seq};
use super::restore::room::{Free, Room};
use super::restore::slow;
use super::restore_db::choose::lost_one;
use super::restore_disk::choose::{Offer, offer};
use crate::objectstore_service::is_valid_project_id;
use anyhow::{Context, Result, bail, ensure};
use copies::ControlCopy;
use disk::Stranger;
pub(in crate::offsite) use disk::one_filesystem;
use ending::Live;
use fetch::{check_age, host_key};
use jkbase_control::store::{
    MovedToNewHost, NEEDS_FILE, NeedsSwap, Registered, SnapshotFacts, Store, inspect_snapshot,
    registered_projects,
};
use jkbase_objectstore::ObjectStore;
use jkbase_s3::S3Client;
use jkbase_seal::{HostKey, Identity};
use machine::Machine;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use tracing::info;

/// Staging, in the data dir: a rename puts the store in place.
const STAGING: &str = "control-restore";

pub(crate) struct Request<'a> {
    /// The bucket the copy is in.
    pub(crate) s3: &'a S3Client,
    pub(crate) copy: &'a ControlCopy,
    /// Made if there is none.
    pub(crate) host_key_file: &'a Path,
    /// Set every project's files on this disk aside, without asking the store there whose they are.
    pub(crate) set_all_aside: bool,
    /// Take a copy whose own date doesn't match its upload, or that has none.
    pub(crate) accept_age: bool,
    pub(crate) now: u64,
    /// Asked with what the copy says of itself and the projects whose files here are to be set
    /// aside, before anything outside staging is written.
    pub(crate) confirm: &'a dyn Fn(&SnapshotFacts, &[String]) -> Result<()>,
    pub(crate) disk: &'a dyn Fn(&Path) -> Result<Free>,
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
    /// Other projects' files are aside, the empty indexes are made.
    Guarded,
    /// The old store has its second name, and the list of needs speaks for both.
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
    /// Projects whose managed database `restore-db --all` brings back, and with a copy of their files.
    pub(crate) databases: Vec<String>,
    pub(crate) files: Vec<String>,
    /// Projects with a copy of their app's disk that `restore-disk --all` puts back, and those of
    /// whose copies it takes one only by name.
    pub(crate) disks: Vec<String>,
    pub(crate) disks_by_record: Vec<String>,
    /// Where the control store that was here is now.
    pub(crate) replaced: Option<PathBuf>,
    /// That one and those that earlier runs replaced. After a run that was cut off, the server's
    /// own is one of these.
    pub(crate) kept: Vec<PathBuf>,
    /// Where other projects' files are now, those an earlier run set aside included.
    pub(crate) set_aside: Vec<PathBuf>,
}

type Projects = HashMap<String, Registered>;

/// Restore `req.copy` to `m`.
pub(crate) async fn restore(
    req: Request<'_>,
    recovery: Identity,
    m: &mut Machine<'_>,
) -> Result<Report> {
    let (data, staging) = (m.data, m.staging());
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging)
        .with_context(|| format!("creating {}", staging.display()))?;
    let staged = &staging.join(install::LIVE);
    let was = whose(&req, m).await?;
    let recovery = fetch::fetch(&req, recovery, staged).await?;
    req.done(Step::Fetched)?;
    let path = staged.to_path_buf();
    let (facts, now) = contained(async move {
        let facts = inspect_snapshot(&path)?;
        Ok((facts, registered_projects(&path)?))
    })
    .await
    .context("that copy is not a usable control store")?;
    if !req.accept_age {
        check_age(&facts, req.copy.uploaded_unix)?;
    }
    let mut stays = disk::same_projects(&was, &now);
    let keyless = disk::without_their_key(&stays, &was, &now);
    stays.retain(|id| !keyless.contains(id));
    let strangers = disk::strangers(data, &stays, &staging).await?;
    let mut keyless_here = ids(&strangers);
    keyless_here.retain(|id| keyless.contains(id));
    ensure!(
        keyless_here.is_empty(),
        "the control store that is here has the data keys of these projects, which have files on \
         this disk, and the copy doesn't: {}. With the copy, what those files have in the slow tier \
         could never be read. Choose a copy uploaded later (--version): a key is used only once \
         a copy has it. Or go on with the control store that is here, if it works. If neither can \
         be, add --set-all-aside: it moves every project's files out of the way, and the store \
         that is kept has their keys",
        keyless_here.join(", ")
    );
    disk::check_movable(data, &strangers)?;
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
    let (mut disks, mut disks_by_record) = (Vec::new(), Vec::new());
    for p in &projects {
        if lost_one(&store, &p.id)? {
            databases.push(p.id.clone());
        }
        if !files_copies(&store, &p.id)?.is_empty() {
            files.push(p.id.clone());
        }
        match offer(&store, &p.id, req.now)? {
            Offer::Unasked => disks.push(p.id.clone()),
            Offer::ByRecord => disks_by_record.push(p.id.clone()),
            Offer::Nothing => {}
        }
    }
    let ids: Vec<&str> = projects.iter().map(|p| p.id.as_str()).collect();
    m.interrupt.placing(ending::HALFWAY);
    guard(&req, &store, &ids, &strangers, m).await?;
    let needs = store.needs()?;
    // Closed: the file is what goes live.
    drop(store);
    req.done(Step::Guarded)?;

    if let Some(old) = &m.old {
        m.kept = Some(install::keep(data, old, req.now)?);
        sync_dir(data)?;
    }
    // Before the store it speaks of: the mail edge may start before the server, which would write
    // it, and an old build of either is refused by nothing else (docs/start-check.md).
    let swap = m.needs.insert(NeedsSwap::begin(data.join(NEEDS_FILE))?);
    swap.both(&needs)?;
    req.done(Step::Kept)?;
    install::install(data, staged, m.old.is_some())?;
    m.live = Live::Restored;
    req.done(Step::Installed)?;
    // The old store can't come back now, whatever the disk still had to write.
    sync_dir(data)?;
    if let Some(swap) = &m.needs {
        swap.done(&needs)?;
    }
    install::settle(data, staged)?;
    Ok(Report {
        facts,
        moved,
        host_key_made,
        databases,
        files,
        disks,
        disks_by_record,
        replaced: m.kept.clone(),
        kept: install::all_kept(data)?,
        set_aside: disk::set_aside(data)?,
    })
}

/// The projects whose files are on this disk, by the store being replaced. None if there is no
/// store, or everything is to be set aside unasked.
async fn whose(req: &Request<'_>, m: &Machine<'_>) -> Result<Projects> {
    if req.set_all_aside {
        return Ok(Projects::new());
    }
    let staging = &m.staging();
    let Some(old) = &m.old else {
        let unknown = disk::strangers(m.data, &HashSet::new(), staging).await?;
        ensure!(
            unknown.is_empty(),
            "there are files of projects on this disk ({}), but no control store to say which \
             projects those were. Add --set-all-aside to have them moved out of the way",
            ids(&unknown).join(", ")
        );
        return Ok(Projects::new());
    };
    // A copy: a crash leaves a store that opening repairs, and the old one is kept as it is.
    let copy = staging.join("replaced");
    let room = Room::new(req.disk, staging)?;
    room.ensure(room.to_fetch(old.len()?, 0))?;
    old.copy_to(&copy)?;
    let path = copy.clone();
    let read = contained(async move { registered_projects(&path) }).await;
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
    m: &mut Machine<'_>,
) -> Result<()> {
    let (data, objectstore) = (m.data, m.objectstore());
    let goes = |live: &Path| strangers.iter().any(|s| data.join(&s.path) == live);
    let new_roots = m.staging().join("objectstore");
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
    m.placing.set_aside(data, strangers, req.now)?;
    for (from, to) in placed {
        m.placing.rename(from, to)?;
    }
    m.placing.sync()?;
    sync_dir(&objectstore)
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

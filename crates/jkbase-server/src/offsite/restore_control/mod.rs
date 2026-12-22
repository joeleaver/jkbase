//! `jkbase-server restore-control`: after the whole server is lost, put its control store
//! (projects, owners, keys, the catalogue of copies) back on a new machine from an off-host copy,
//! with only the recovery key. Procedure: `docs/restore-control.md`.
//!
//! 1. **List** ([`copies`]) what the provider holds; there is no catalogue to ask.
//! 2. **Fetch** the one chosen into staging and check it: it opens with the recovery key, is
//!    whole, is a control store, and was taken when it was uploaded. A copy that fails is an
//!    error, never a reason to take an older one unasked (P0-RSTC-1).
//! 3. **Move it to this machine**, still in staging ([`Store::move_to_new_host`]): every data key
//!    wrapped again under this machine's host key, then read back from disk and compared.
//! 4. **Guard what isn't restored yet.** The projects' object stores are lost too.
//!    [`NEW_HOST_HOLD`] keeps the slow tier from deleting copies no index names now, and each
//!    project that had an index gets an empty one numbered past all the lost one's copies:
//!    numbered from zero, a confirmation of an old copy would pass for one of the new index, and
//!    free local files no backup names (P0-RSTC-3).
//! 5. **Install** ([`install`]).
//!
//! **What the recovery key proves.** Copies are sealed *to* public keys, which are no secret: the
//! envelope shows that nothing was changed since it was sealed, not who sealed it. Whoever has
//! the bucket's write key and the public keys can make a copy that passes every check here. So ids
//! in it are checked before they become paths, and the operator is told what the copy says and
//! asked before anything outside staging is written.

pub(crate) mod cli;
mod copies;
mod install;
#[cfg(test)]
mod tests;

use super::restore::SEQ_MARGIN;
use super::restore::install::{check_owner, contained, remove_tree, sync_dir, write_durable};
use super::restore::pick::{copies as files_copies, highest_seq};
use super::restore::room::{Free, Room, SPARE_BYTES, on_disk};
use crate::objectstore_service::is_valid_project_id;
use crate::slow_remote::provider_check::NEW_HOST_HOLD;
use anyhow::{Context, Result, ensure};
use copies::ControlCopy;
use jkbase_backup::{ItemKind, fetch_control_store};
use jkbase_control::store::{MovedToNewHost, SnapshotFacts, Store, inspect_snapshot};
use jkbase_objectstore::ObjectStore;
use jkbase_s3::S3Client;
use jkbase_seal::{HostKey, Identity};
use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use tracing::info;

/// Staging, in the data dir: a rename puts the store in place.
const STAGING: &str = "control-restore";
/// How far a copy's own date may be from its upload: a send is retried within hours.
const MAX_AGE_GAP: u64 = 24 * 3600;

pub(crate) struct Request<'a> {
    pub(crate) data_dir: &'a Path,
    /// The bucket the copy is in.
    pub(crate) s3: &'a S3Client,
    pub(crate) copy: &'a ControlCopy,
    /// Made if there is none.
    pub(crate) host_key_file: &'a Path,
    /// Go on though a control store is there, keeping it.
    pub(crate) replace: bool,
    /// Take a copy whose own date doesn't match its upload, or that has none.
    pub(crate) accept_age: bool,
    pub(crate) now: u64,
    /// Asked with what the copy says of itself, before anything outside staging is written.
    pub(crate) confirm: &'a dyn Fn(&SnapshotFacts) -> Result<()>,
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
    /// The slow tier's hold is up and the empty indexes are made.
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
}

/// Restore `req.copy`. On an error the live control store is as it was; running it again starts
/// over, and takes the host key an earlier run made.
pub(crate) async fn restore(req: Request<'_>, recovery: Identity) -> Result<Report> {
    let data = req.data_dir;
    let dir = File::open(data).with_context(|| format!("data dir {}", data.display()))?;
    check_owner(data)?;
    let _alone = install::lock(dir, "another restore-control is running on this data dir")?;
    let old = install::existing(data, req.replace)?;

    let staging = data.join(STAGING);
    remove_tree(&staging)?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging)
        .with_context(|| format!("creating {}", staging.display()))?;
    let staged = staging.join(install::LIVE);
    let done = stage_and_install(&req, recovery, &staged, old.as_ref()).await;
    // It holds every secret of the platform; a crash leaves it to the next run.
    let cleaned = remove_tree(&staging);
    let report = done?;
    cleaned?;
    Ok(report)
}

async fn stage_and_install(
    req: &Request<'_>,
    recovery: Identity,
    staged: &Path,
    old: Option<&install::Existing>,
) -> Result<Report> {
    let data = req.data_dir;
    let recovery = fetch(req, recovery, staged).await?;
    req.done(Step::Fetched)?;
    let path = staged.to_path_buf();
    let facts = contained(async move { inspect_snapshot(&path) })
        .await
        .context("that copy is not a usable control store")?;
    if !req.accept_age {
        check_age(&facts, req.copy.uploaded_unix)?;
    }
    (req.confirm)(&facts)?;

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
    let objectstore = data.join("objectstore");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&objectstore)?;
    sync_dir(data)?;
    write_durable(&objectstore.join(NEW_HOST_HOLD), HOLD_TEXT)?;
    for p in &projects {
        number_index(&store, &objectstore, &p.id).await?;
    }
    sync_dir(&objectstore)?;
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
    })
}

const HOLD_TEXT: &str = "Written by jkbase-server restore-control. While this file is here, \
    nothing in the slow tier is deleted for being unknown to every index or queued for deletion.\n\
    Remove it once every project's files are restored: see docs/restore-control.md.\n";

/// Fetch the copy to `staged`, opened. The recovery key is lent to the one doing it.
async fn fetch(req: &Request<'_>, recovery: Identity, staged: &Path) -> Result<Identity> {
    let dir = staged.parent().context("staging has no parent")?;
    let room = Room::new(req.disk, dir)?;
    let sealed = req.copy.size;
    // Nothing says how large it is opened, so at least that it isn't smaller than sealed.
    room.ensure(room.to_fetch(sealed, sealed))?;
    // It may grow as its rows are rewritten: half of what is free.
    let free = (req.disk)(dir)?.bytes;
    let max = free
        .saturating_sub(SPARE_BYTES)
        .saturating_sub(on_disk(sealed, room.block))
        / 2;
    let lent = Identity::from_file_text(&recovery.to_secret_string())?;
    fetch_control_store(req.s3, &req.copy.version_id, sealed, max, lent, dir, staged)
        .await
        .with_context(|| {
            format!(
                "copy {} can't be fetched whole and opened with this recovery key \
                 (at most {max} bytes of it, for want of disk space)",
                req.copy.version_id
            )
        })?;
    Ok(recovery)
}

/// Refuse a copy that wasn't taken when it was uploaded: an old one, sent again by whoever wants
/// revoked keys and deleted projects back, is as genuine as the day it was made.
fn check_age(facts: &SnapshotFacts, uploaded: u64) -> Result<()> {
    let taken = facts.taken_unix.context(
        "that copy doesn't say when it was taken, so it may be an old one uploaded again. \
         Add --accept-age if you know better",
    )?;
    ensure!(
        taken.abs_diff(uploaded) <= MAX_AGE_GAP,
        "that copy was taken {}, but uploaded {}: it may be an old one uploaded again. \
         Choose another with --version, or add --accept-age if you know better",
        super::restore::cli::utc(taken),
        super::restore::cli::utc(uploaded)
    );
    Ok(())
}

/// This machine's host key, made if there is none (`true`): readable by its owner only, and never
/// over an existing file.
fn host_key(path: &Path) -> Result<(HostKey, bool)> {
    let what = || format!("host key {}", path.display());
    match path.symlink_metadata() {
        Ok(_) => Ok((HostKey::load(path).with_context(what)?, false)),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            Ok((HostKey::create_file(path).with_context(what)?, true))
        }
        Err(e) => Err(e).with_context(what),
    }
}

fn has_database_copy(control: &Store, project: &str) -> Result<bool> {
    for (id, item) in control.list_backup_items(project)? {
        if item.kind == ItemKind::Database && !control.list_backup_copies(&id)?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Give `project` an index numbered past every one it had, if it had any (module docs).
async fn number_index(control: &Store, objectstore: &Path, project: &str) -> Result<()> {
    let seen = highest_seq(control, project)?;
    if seen == 0 {
        return Ok(());
    }
    let past = seen
        .checked_add(SEQ_MARGIN)
        .context("sequence numbers exhausted")?;
    let root = objectstore.join(project);
    contained(async move { Ok(ObjectStore::open(root)?.bump_seq_past(past).await?) })
        .await
        .with_context(|| {
            format!(
                "numbering project {project}'s index; if it is damaged, move the directory \
                 {project} out of {} and run this again",
                objectstore.display()
            )
        })?;
    Ok(())
}

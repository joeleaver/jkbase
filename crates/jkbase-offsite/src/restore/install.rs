//! Swapping a staged root in for the live one, so that a crash anywhere leaves the project with
//! either its old object store or the restored one, whole, and a rerun finishes the job.
//!
//! - **The marker** ([`RESTORE_MARKER`]) goes down, durable, before anything live moves and comes
//!   up last. While it exists the slow tier's provider check deletes nothing, whoever reads it
//!   ([`jkbase_storage::slow_remote::provider_check`]); its content is ours alone and says which restore is under way.
//! - **One exchange.** The staged root is moved beside the replaced ones, then exchanged with the
//!   live root in a single rename: there is no moment without a store, and what was live is
//!   never in a place the restore deletes from (P0-RST-3).
//! - **The stamp**, the marker's nonce in a file of the staged root, tells a rerun which side of
//!   the exchange it is on. After it, only the finishing steps are left, each safe to repeat; the
//!   restored root may have taken writes by then and is never replaced again.
//! - The index's sequence number is raised while it is still in staging: no index is ever live
//!   that could reuse a number an earlier backup released local files by.
//! - **A damaged index panics its reader** as often as it errs, so every index that has been live
//!   is read under [`contained`]. The replaced one may be past reading: its off-host files are
//!   then counted by a bound (P0-LED), and the restore finishes.

use super::super::files_ledger::{Incarnation, count_replaced, hand_over, unread_bound};
use super::{Request, Step};
use anyhow::{Context, Result, bail, ensure};
use jkbase_control::store::{LedgerOwner, Store, Usage};
use jkbase_objectstore::{BackupCopyReader, ObjectStore};
use jkbase_seal::ObjectId;
use jkbase_storage::slow_remote::provider_check::RESTORE_MARKER;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// In a restored root until its restore is finished: the marker's nonce.
pub(super) const STAMP: &str = ".index-restore-stamp";
/// A marker is a few hundred bytes; nothing longer is ours.
const MAX_MARKER: u64 = 4096;

/// Which restore is under way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Marker {
    pub(super) project: String,
    pub(super) record: String,
    pub(super) nonce: String,
    /// Whose the live store was, and what the ledger held for it, before the exchange: the
    /// server may run, and the project be deleted, before the replaced files are counted.
    pub(super) generation: String,
    tenant: Option<String>,
    held: Usage,
}

impl Marker {
    fn owner(&self) -> LedgerOwner<'_> {
        LedgerOwner::of(self.tenant.as_deref(), &self.project)
    }

    /// Whose store was replaced; it may be gone.
    pub(super) fn incarnation(&self) -> Incarnation {
        Incarnation {
            id: self.project.clone(),
            generation: self.generation.clone(),
            tenant: self.tenant.clone(),
        }
    }
}

/// Run `f` as a task of its own, so that a panic in it is an error here.
pub(crate) async fn contained<T: Send + 'static>(
    f: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    tokio::spawn(f)
        .await
        .context("the index broke its reader")?
}

/// Every path a restore of one project uses.
pub(super) struct Places {
    objectstore: PathBuf,
    replaced: PathBuf,
    pub(super) live: PathBuf,
    /// This project's staging: holds nothing live, so it may be emptied at any time.
    pub(super) staging: PathBuf,
}

impl Places {
    /// `project` must be a valid project id: it becomes a path. Makes nothing.
    pub(super) fn of(data_dir: &Path, project: &str) -> Self {
        let objectstore = data_dir.join("objectstore");
        let restore = data_dir.join("objectstore-restore");
        Self {
            live: objectstore.join(project),
            staging: restore.join("staging").join(project),
            replaced: restore.join("replaced"),
            objectstore,
        }
    }

    /// Make the directories, and check that a root can be swapped between them.
    pub(super) fn make(&self) -> Result<()> {
        for d in [&self.objectstore, &self.staging, &self.replaced] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(d)
                .with_context(|| format!("creating {}", d.display()))?;
        }
        check_owner(&self.objectstore)?;
        ensure!(
            self.objectstore.metadata()?.dev() == self.staging.metadata()?.dev(),
            "{} and {} are on different filesystems, so no rename can swap them",
            self.objectstore.display(),
            self.staging.display()
        );
        Ok(())
    }

    fn marker_path(&self) -> PathBuf {
        self.objectstore.join(RESTORE_MARKER)
    }

    /// End the restore: its marker goes, durably.
    pub(super) fn lower_marker(&self) -> Result<()> {
        remove_file(&self.marker_path())?;
        sync_dir(&self.objectstore)
    }

    /// Where `m`'s staged root waits for the exchange, and the replaced one stays after it.
    pub(super) fn aside(&self, m: &Marker) -> PathBuf {
        self.replaced.join(format!("{}-{}", m.project, m.nonce))
    }

    /// The restore under way, if any. A marker this command didn't write is an error: whoever
    /// did is in the middle of something.
    pub(super) fn marker(&self) -> Result<Option<Marker>> {
        let path = self.marker_path();
        let text = match std::fs::metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).context("reading the restore marker"),
            Ok(m) if m.len() > MAX_MARKER => String::new(),
            Ok(_) => std::fs::read_to_string(&path).context("reading the restore marker")?,
        };
        let m: Option<Marker> = serde_json::from_str(&text).ok();
        match m.filter(|m| ObjectId::from_hex(&m.nonce).is_ok()) {
            Some(m) => Ok(Some(m)),
            None => bail!(
                "{} was not written by this command: another restore is under way",
                path.display()
            ),
        }
    }

    /// Whether `m`'s exchange has happened: the live root is the one it staged.
    pub(super) fn swapped(&self, m: &Marker) -> Result<bool> {
        Ok(stamp_of(&self.live)?.as_deref() == Some(&m.nonce))
    }

    /// Start staging for `record` afresh, keeping what an earlier run of the same record
    /// fetched. Returns the root to build and the scratch directory.
    pub(super) fn prepare(
        &self,
        record: &str,
        under_way: Option<&Marker>,
    ) -> Result<(PathBuf, PathBuf)> {
        let (root, scratch) = (self.staging.join("root"), self.staging.join("scratch"));
        let of = self.staging.join("record");
        if read_or_none(&of)?.as_deref() != Some(record) {
            remove_tree(&root)?;
            write_durable(&of, record)?;
        }
        if let Some(m) = under_way {
            let aside = self.aside(m);
            // Moved aside, not yet exchanged. Any other directory there is not ours to touch.
            if aside.exists() {
                ensure!(
                    stamp_of(&aside)?.as_deref() == Some(&m.nonce),
                    "{} is a store that restore replaced, and what it put in place is gone; \
                     end it with --abandon, then restore again",
                    aside.display()
                );
                remove_tree(&root)?;
                std::fs::rename(&aside, &root)?;
            }
        }
        remove_tree(&scratch)?;
        for d in [&root, &scratch] {
            std::fs::create_dir_all(d)?;
        }
        // Rebuilt from the copy every time: an earlier run may have changed it.
        remove_file(&ObjectStore::index_path(&root))?;
        remove_file(&root.join(STAMP))?;
        probe_exchange(&scratch)?;
        Ok((root, scratch))
    }
}

/// Files another user makes here would be ones the server can't open.
pub(crate) fn check_owner(dir: &Path) -> Result<()> {
    owned_by(dir, &dir.metadata()?, euid())
}

/// The restore commands make files in the data dir, so only the user the server runs as may run them:
/// anyone else's are ones it can't open, or that stay in that user's hands. Who that is shows in the
/// control store, which the server made itself. The directory may be another's (made at setup, by an
/// admin who then runs the server as root); it counts only where there is no store yet.
pub(crate) fn check_server_user(data: &Path) -> Result<()> {
    is_server_user(&data.join("jkbase.redb"), data, euid())
}

pub(super) fn is_server_user(store: &Path, data: &Path, euid: u32) -> Result<()> {
    // The entry itself: a link the directory's owner made mustn't lend them its target's owner.
    match store.symlink_metadata() {
        Ok(entry) => owned_by(store, &entry, euid),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let dir = data
                .metadata()
                .with_context(|| data.display().to_string())?;
            owned_by(data, &dir, euid).context(
                "there is no control store here to tell the server's user by, so the data dir's \
                 owner counts. On a new machine whose server is to run as you, give yourself the \
                 directory (chown it alone); else check --data-dir",
            )
        }
        Err(e) => Err(e).with_context(|| store.display().to_string()),
    }
}

fn owned_by(path: &Path, is: &std::fs::Metadata, euid: u32) -> Result<()> {
    let uid = is.uid();
    ensure!(
        uid == euid,
        "{} belongs to uid {uid}, not to you ({euid}): run this as the server's user",
        path.display()
    );
    Ok(())
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and can't fail.
    unsafe { libc::geteuid() }
}

/// The marker for a restore of `record` to `project` (not yet written): a new one, or the one
/// under way holding the most the ledger ever did.
pub(super) fn marker_for(
    control: &Store,
    under_way: Option<Marker>,
    project: &Incarnation,
    record: &str,
) -> Result<Marker> {
    let mut held = control.backup_held(project.owner(), &project.id)?;
    if let Some(m) = &under_way {
        held.bytes = held.bytes.max(m.held.bytes);
        held.files = held.files.max(m.held.files);
    }
    Ok(Marker {
        project: project.id.clone(),
        record: record.to_string(),
        nonce: under_way.map_or_else(|| ObjectId::random().to_hex(), |m| m.nonce),
        generation: project.generation.clone(),
        tenant: project.tenant.clone(),
        held,
    })
}

/// Stamp the staged `root`, closed and whole, and make every byte of it durable.
pub(super) fn seal_staged(root: &Path, m: &Marker) -> Result<()> {
    write_durable(&root.join(STAMP), &m.nonce)?;
    let dir = File::open(root)?;
    // SAFETY: `dir` is an open descriptor for the length of the call. One call for the whole
    // filesystem: a fan directory's own entry is synced by nothing else.
    if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("syncing the staged store");
    }
    Ok(())
}

/// Write the marker, durable, before anything live moves.
pub(super) fn raise_marker(p: &Places, m: &Marker) -> Result<()> {
    write_durable(&p.marker_path(), &serde_json::to_string(m)?)
}

/// Move the staged root beside the replaced ones: from here it is not staging's to delete.
pub(super) fn move_aside(p: &Places, root: &Path, m: &Marker) -> Result<()> {
    std::fs::rename(root, p.aside(m))?;
    sync_dir(&p.replaced)
}

/// Make the staged root live. What was live, if anything, is then where the staged one was.
pub(super) fn exchange_roots(p: &Places, m: &Marker) -> Result<()> {
    let aside = p.aside(m);
    if p.live.symlink_metadata().is_ok() {
        exchange(&aside, &p.live).context("exchanging the live store with the restored one")?;
    } else {
        std::fs::rename(&aside, &p.live)?;
    }
    sync_dir(&p.objectstore)?;
    sync_dir(&p.replaced)
}

/// Everything after the exchange, each step safe to repeat: the ledger, then the marker, whose
/// removal ends the restore. Returns where the replaced store is, if there was one.
pub(super) async fn finish(
    control: &Store,
    p: &Places,
    project: &Incarnation,
    m: &Marker,
    req: &Request<'_>,
) -> Result<Option<PathBuf>> {
    let unreadable = "the restored store, already live, can't be read; \
                      end this restore with --abandon, then restore again";
    let kept = Named::by(&p.live).await.context(unreadable)?;
    let replaced = Some(p.aside(m)).filter(|d| d.exists());
    count(control, p, m, project, kept, req.now).await?;
    req.done(Step::Counted)?;
    let (c, live, inc) = (control.clone(), p.live.clone(), project.clone());
    contained(async move { hand_over(&c, &ObjectStore::open(live)?, &inc).await })
        .await
        .context(unreadable)?;
    remove_tree(&p.staging)?;
    req.done(Step::Settled)?;
    // Before the stamp: a marker without one would read as not yet exchanged.
    p.lower_marker()?;
    req.done(Step::Unmarked)?;
    remove_file(&p.live.join(STAMP))?;
    Ok(replaced)
}

/// Count the off-host files only `m`'s replaced store knew of, `kept` being what the live one
/// names: by file id, which counts each once however many restores replace a store naming it, or
/// by a bound if that index can't be read or `project` is gone.
pub(super) async fn count(
    control: &Store,
    p: &Places,
    m: &Marker,
    project: &Incarnation,
    kept: Named,
    now: u64,
) -> Result<()> {
    let old = p.aside(m);
    if !ObjectStore::index_path(&old).exists() {
        // A new machine, say: nothing went wrong, there is just nothing to read.
        info!(project = %project.id,
            "no store with an index was here to replace: what is off-host is counted by a bound");
        let unread = unread_bound(&old, &kept.segments, m.held)?;
        return settle(control, m, unread, now);
    }
    let counted = {
        let (control, old, project) = (control.clone(), old.clone(), project.clone());
        let files = kept.files;
        contained(async move { count_replaced(&control, &old, &files, &project, now).await }).await
    };
    match counted {
        Ok(()) => settle(control, m, Usage::default(), now),
        Err(e) => {
            warn!(project = %project.id, error = format!("{e:#}"),
                "can't count the replaced store's off-host files one by one; using a bound");
            let unread = unread_bound(&old, &kept.segments, m.held)?;
            settle(control, m, unread, now)
        }
    }
}

/// Once per restore, whoever finishes it.
fn settle(control: &Store, m: &Marker, unread: Usage, now: u64) -> Result<()> {
    control.settle_replaced(m.owner(), &m.project, &m.generation, &m.nonce, unread, now)?;
    Ok(())
}

/// What a root's index says is off-host: its segments and the files they are in.
#[derive(Default)]
pub(super) struct Named {
    files: HashSet<String>,
    segments: HashSet<String>,
}

impl Named {
    pub(super) async fn by(root: &Path) -> Result<Self> {
        let path = ObjectStore::index_path(root);
        contained(async move {
            let index = BackupCopyReader::open(&path)?;
            let (mut out, mut after) = (Self::default(), None::<String>);
            loop {
                let page = index.parts(after.as_deref(), 4096)?;
                let Some(last) = page.last() else { break };
                after = Some(last.segment.clone());
                for part in page {
                    out.files.insert(part.sent.file_id);
                    out.segments.insert(part.segment);
                }
            }
            Ok(out)
        })
        .await
    }
}

pub(super) fn stamp_of(root: &Path) -> Result<Option<String>> {
    read_or_none(&root.join(STAMP))
}

fn read_or_none(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub(crate) fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

pub(crate) fn remove_tree(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing {}", dir.display()))
}

/// `text` at `path`, whole or not at all, and durable.
pub(crate) fn write_durable(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("a path with no directory")?;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    sync_dir(dir)
}

/// Swap two paths in one step.
fn exchange(a: &Path, b: &Path) -> Result<()> {
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
    let (a, b) = (c(a)?, c(b)?);
    // SAFETY: both are valid NUL-terminated paths for the length of the call.
    let r = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// Find out before fetching anything that this filesystem can't exchange two directories.
fn probe_exchange(scratch: &Path) -> Result<()> {
    let (a, b) = (scratch.join("a"), scratch.join("b"));
    std::fs::create_dir(&a)?;
    std::fs::create_dir(&b)?;
    exchange(&a, &b).context("this filesystem can't exchange two directories")?;
    std::fs::remove_dir(&a)?;
    std::fs::remove_dir(&b)?;
    Ok(())
}

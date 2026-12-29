//! Fetching a copy and giving it the disk's name, whole or not at all.
//!
//! **Order.** The app's memory snapshot goes first: resumed on another disk, the guest would write
//! what it remembers of the old one over it. Then the project's own directory says whose it is
//! ([`super::owner`]); then a disk that is replaced gets a second name in it; then the mark is
//! written, for the very file in staging; then that file gets the disk's name, in one step. So the
//! name always leads to a whole disk, the old or the new, and the old one never loses its last name.
//! Nothing has to be remembered for a rerun: what a run that was cut off left is a mark that doesn't
//! hold ([`super::mark`]) or a second name of the disk still in use, and [`Places::tidy`] takes both
//! away.
//!
//! **A replaced disk is kept, and nobody deletes it** but with its project: for a while it may be the
//! only place that has what was written since the copy.
//!
//! An opened copy is a tenant's data: staging is readable only by us, and goes at every start,
//! error, Ctrl-C and end.

use super::super::restore::Opener;
use super::super::restore::fetch::{fetch_disk, open_copy};
use super::super::restore::install::{remove_file, remove_tree, sync_dir};
use super::super::restore::interrupt::Interrupt;
use super::super::restore::pick::Picked;
use super::super::restore::room::{Estimate, Free, Room};
use super::super::restore_control::one_filesystem;
use super::choose::Kind;
use super::free::Holders;
use super::mail::mail_in_place_ending;
use super::mark::{self, MARK, Mark};
use super::owner::{self, Whose};
use crate::db_backup_store::private_dir;
use anyhow::{Context, Result, anyhow, bail, ensure};
use jkbase_common::vm_paths;
use jkbase_common::vm_role::VmRole;
use jkbase_control::store::Store;
use jkbase_layer_plan::SourceOffer;
use jkbase_mail_disk::FileIs;
use jkbase_s3::S3Client;
use jkbase_storage::objectstore_service::is_valid_project_id;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Of the data dir: a directory for each project, and staging.
pub(super) const ROOT: &str = "disk-restore";
/// No project id begins with a dot.
const STAGING: &str = ".restore";
const KEPT: &str = "replaced-";

/// Said when a second signal ends a run while it puts a disk in place.
const HALFWAY: &str = "Stopped halfway, as by a crash: the project has the disk it had, if any, or \
    the copy, whole either way. Its VM, if it still ran, may be stopped.\n\
    Next: run this again with the same copy, without --replace. If it says that a disk is here, that \
    is the one from before: then add --replace. If you don't run it again, delete \
    disk-restore/.restore in the data directory: it may hold a tenant's disk.";

/// The steps a crash can fall between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Fetched,
    /// Of a disk in use: its VM is gone.
    Stopped,
    /// And its loops are.
    Freed,
    /// The app's memory snapshot is gone.
    Forgot,
    /// The project's directory says whose it is.
    Owned,
    /// The disk to be replaced has a second name.
    Kept,
    /// The mark is there.
    Noted,
    /// Of a mail disk: what an upgrade left is gone.
    Cleared,
    /// Of a mail disk: the plane's row holds it.
    Held,
    /// The copy has the disk's name.
    Placed,
}

/// What is under a disk's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Here {
    Nothing,
    Disk,
    /// Under the name it had before disks were loop-managed. The server renames it at its next
    /// start, or deletes it if there is an `.img` by then: so it counts, `.img` or not.
    Legacy,
    /// No file at all: not ours to touch.
    Odd,
}

/// Where a project's disk and what this command keeps of it are.
pub(super) struct Places {
    pub(super) live: PathBuf,
    legacy: PathBuf,
    /// The project's directory: it goes with the project.
    pub(super) own: PathBuf,
    pub(super) mark: PathBuf,
}

impl Places {
    pub(super) fn of(data: &Path, project: &str) -> Result<Self> {
        ensure!(is_valid_project_id(project), "no project id: {project:?}");
        let disks = vm_paths::data_disks(data, VmRole::App);
        let own = data.join(ROOT).join(project);
        Ok(Self {
            live: disks.join(format!("{project}.img")),
            legacy: disks.join(format!("{project}.ext4")),
            mark: own.join(MARK),
            own,
        })
    }

    pub(super) fn here(&self) -> Result<Here> {
        let is = |p: &Path| match p.symlink_metadata() {
            Ok(md) => Ok(Some(md.is_file())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| p.display().to_string()),
        };
        Ok(match (is(&self.legacy)?, is(&self.live)?) {
            (Some(_), _) => Here::Legacy,
            (None, Some(true)) => Here::Disk,
            (None, Some(false)) => Here::Odd,
            (None, None) => Here::Nothing,
        })
    }

    /// The disks replaced so far that are still there, oldest first. Whose they are, only
    /// [`super::owner`] says.
    pub(super) fn kept(&self) -> Result<Vec<PathBuf>> {
        Ok(self
            .names()?
            .into_iter()
            .filter(|(_, l)| !l)
            .map(|(k, _)| k)
            .collect())
    }

    /// All that was given a name to be kept, and whether it is the disk in use: a run that was cut
    /// off leaves that.
    fn names(&self) -> Result<Vec<(PathBuf, bool)>> {
        let live = match self.live.symlink_metadata() {
            Ok(md) => Some((md.dev(), md.ino())),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| self.live.display().to_string()),
        };
        let entries = match std::fs::read_dir(&self.own) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            d => d.with_context(|| self.own.display().to_string())?,
        };
        let mut out = Vec::new();
        for e in entries {
            let e = e?;
            if e.file_name().to_string_lossy().starts_with(KEPT) {
                let md = e.path().symlink_metadata()?;
                out.push((e.path(), live == Some((md.dev(), md.ino()))));
            }
        }
        out.sort();
        Ok(out)
    }

    /// Give the disk in use a second name.
    fn keep(&self, now: u64) -> Result<PathBuf> {
        for n in 0..1000 {
            let to = self.own.join(match n {
                0 => format!("{KEPT}{now}.img"),
                n => format!("{KEPT}{now}-{n}.img"),
            });
            match std::fs::hard_link(&self.live, &to) {
                Ok(()) => return Ok(to),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).with_context(|| format!("keeping {}", to.display())),
            }
        }
        bail!("{} is full of replaced disks", self.own.display())
    }

    /// Take away what a run that didn't finish left: second names of the disk in use, and a mark
    /// that doesn't hold. Nothing in a directory that isn't the project's.
    fn tidy(&self, data: &Path, control: &Store, project: &str) -> Result<()> {
        let Some(generation) = control.project_generation(project)? else {
            return Ok(());
        };
        match owner::whose(&self.own, project, &generation)? {
            Whose::Nobodys | Whose::Theirs => {}
            Whose::Formers | Whose::Unknown => return Ok(()),
        }
        for (name, _) in self.names()?.iter().filter(|(_, live)| *live) {
            remove_file(name)?;
        }
        if mark::restored(data, control, project)?.is_none() {
            remove_file(&self.mark)?;
        }
        // A mark that was being written.
        remove_file(&self.mark.with_extension("tmp"))?;
        owner::drop_if_bare(&self.own)
    }
}

/// Which loops are on an image, or on one that had its name.
pub(super) type LoopsOn<'a> = &'a dyn Fn(&Path) -> Result<Vec<String>>;

/// The machine to place disks on.
pub(super) struct Placer<'a> {
    /// What of a project it places.
    pub(super) kind: Kind,
    pub(super) control: &'a Store,
    pub(super) data: &'a Path,
    pub(super) s3: &'a S3Client,
    pub(super) opener: &'a Opener,
    pub(super) interrupt: &'a Interrupt,
    pub(super) now: u64,
    pub(super) disk: &'a dyn Fn(&Path) -> Result<Free>,
    pub(super) loops: LoopsOn<'a>,
    pub(super) holders: &'a dyn Holders,
    /// Which layers a mail VM may run.
    pub(super) source: SourceOffer,
    /// Which file it is, by its birth: of a mail disk's.
    pub(super) born: &'a dyn Fn(&Metadata) -> Option<FileIs>,
    /// Called after each step: tests crash there.
    #[cfg(test)]
    pub(super) after: &'a dyn Fn(Step) -> Result<()>,
}

/// A disk that is in place now.
#[derive(Debug)]
pub(super) struct Placed {
    pub(super) bytes: u64,
    /// It was there before this run, put there by an earlier one: when.
    pub(super) already: Option<u64>,
}

/// Why one wasn't placed.
#[derive(Debug)]
pub(super) struct Failed {
    pub(super) cause: anyhow::Error,
    /// How things stand. Not part of the error: that may quote a copy or the provider, and must
    /// not pass for what the command itself says.
    pub(super) ending: String,
    /// It is in place all the same: only something after that failed.
    pub(super) placed: bool,
}

pub(super) fn staging(data: &Path) -> PathBuf {
    data.join(ROOT).join(STAGING)
}

/// Remove what a run left in staging, if anything.
pub(super) fn clear(data: &Path) -> Result<()> {
    let dir = staging(data);
    remove_tree(&dir).with_context(|| {
        format!(
            "{} is left, and may hold a tenant's disk: delete it",
            dir.display()
        )
    })
}

/// What placing one has done so far.
#[derive(Default)]
pub(super) struct Done {
    /// Its VM ran and was, or was to be, stopped.
    pub(super) stopped: bool,
    pub(super) forgot: bool,
    pub(super) placed: bool,
}

impl Placer<'_> {
    pub(super) fn done(&self, _step: Step) -> Result<()> {
        #[cfg(test)]
        (self.after)(_step)?;
        Ok(())
    }

    /// Refuse unless all of `picked` fit at once, at their full size: the server counts on that, and
    /// their guests may fill them.
    pub(super) fn ensure_room(&self, picked: &[&Picked]) -> Result<()> {
        let root = self.directories()?;
        let room = Room::new(self.disk, &root)?;
        let mut all = Estimate::default();
        for m in picked.iter().filter_map(|p| p.copy.main.as_ref()) {
            all.add(m.data_size, m.sealed_size, room.block);
        }
        room.ensure(all.total())
    }

    /// Make the directories, from one of which files are moved to the other; returns ours.
    pub(super) fn directories(&self) -> Result<PathBuf> {
        let root = self.data.join(ROOT);
        private_dir(&root)?;
        let role = match self.kind {
            Kind::App => VmRole::App,
            Kind::Mail => VmRole::Mail,
        };
        let disks = vm_paths::data_disks(self.data, role);
        std::fs::create_dir_all(&disks).with_context(|| format!("making {}", disks.display()))?;
        ensure!(
            one_filesystem(&root, &disks)?,
            "{} and {} are not on one file system, so a disk can't be put in place in one step",
            root.display(),
            disks.display()
        );
        Ok(root)
    }

    /// Put `picked` in place, instead of the disk that is there only with `replace`.
    pub(super) async fn place(&self, picked: &Picked, replace: bool) -> Result<Placed, Failed> {
        let pid = &picked.project.id;
        let mut done = Done::default();
        let placed = match self.kind {
            Kind::App => self.steps(picked, replace, &mut done).await,
            Kind::Mail => self.mail_steps(picked, replace, &mut done).await,
        };
        let mut problems = Vec::new();
        if placed.is_err()
            && !done.placed
            && let Err(e) = self.tidy(pid)
        {
            problems.push(format!("{e:#}"));
        }
        if let Err(e) = clear(self.data) {
            problems.push(format!("{e:#}"));
        }
        let in_place = placed.is_ok() || done.placed;
        let mut ending = if in_place {
            match self.kind {
                Kind::App => in_place_ending(pid),
                Kind::Mail => mail_in_place_ending(pid),
            }
        } else {
            let stopped = match done.stopped {
                true => {
                    "The VM that ran on the disk was stopped for this, or may yet be: it runs again only once the server does.\n"
                }
                false => "",
            };
            stopped.to_string() + &self.nothing_placed(pid, done.forgot)
        };
        if !problems.is_empty() {
            ending += &format!("\nNot put right by this run: {}.", problems.join("; "));
        }
        self.interrupt.idle(ending.clone());
        let cause = match placed {
            Ok(p) if problems.is_empty() => return Ok(p),
            Ok(_) => anyhow!("not all could be cleaned up"),
            Err(e) => e,
        };
        Err(Failed {
            cause,
            ending,
            placed: in_place,
        })
    }

    fn tidy(&self, project: &str) -> Result<()> {
        match self.kind {
            Kind::App => Places::of(self.data, project)?.tidy(self.data, self.control, project),
            Kind::Mail => self.mail_tidy(project),
        }
    }

    async fn steps(&self, picked: &Picked, replace: bool, done: &mut Done) -> Result<Placed> {
        let (pid, record) = (picked.project.id.as_str(), &picked.copy.record.name);
        let p = Places::of(self.data, pid)?;
        let live = p.live.display();
        let here = p.here()?;
        match here {
            Here::Nothing => {}
            Here::Legacy => bail!(
                "project {pid} has a disk under its name of old ({}): start the server once, which \
                 renames it, before anything replaces it",
                p.legacy.display()
            ),
            Here::Odd => bail!("{live} is no file: see what it is, and move it away"),
            Here::Disk if replace => {}
            Here::Disk => match mark::restored(self.data, self.control, pid)? {
                Some(m) if m.record == *record => {
                    // The run that put it there may have ended before this.
                    self.make_durable(&p)?;
                    return Ok(Placed {
                        bytes: p.live.metadata()?.len(),
                        already: Some(m.restored_unix),
                    });
                }
                _ => bail!(
                    "project {pid} has a disk here ({live}). To put the copy in its place, add \
                     --replace: the one that is here is kept, and its VM, if it still runs, is stopped"
                ),
            },
        }
        let replace = replace && here == Here::Disk;
        self.ensure_can_be_freed(pid, &p.live, replace)?;
        let generation = &picked.project.generation;
        owner::claim(&p.own, pid, generation)?;
        p.tidy(self.data, self.control, pid)?;
        let root = self.directories()?;
        let staging = staging(self.data);
        self.interrupt.staging(&staging, not_placed(pid, false));
        private_dir(&staging)?;
        let (main, _, _) = open_copy(self.control, self.s3, self.opener, picked).await?;
        let staged = staging.join("disk.img");
        let room = Room::new(self.disk, &root)?;
        fetch_disk(self.s3, &main, &staging, &staged, room).await?;
        self.done(Step::Fetched)?;
        // That can take hours.
        self.free(pid, &p.live, replace, HALFWAY, done).await?;
        done.forgot = self.forget_memory(pid)?;
        self.done(Step::Forgot)?;
        private_dir(&p.own)?;
        owner::record(&p.own, pid, generation)?;
        sync_dir(&root)?;
        self.done(Step::Owned)?;
        if here == Here::Disk {
            p.keep(self.now)?;
            sync_dir(&p.own)?;
            self.done(Step::Kept)?;
        }
        let image = staged.metadata()?;
        let of = mark::Of {
            generation,
            item: picked.item.to_string(),
            record,
            taken_unix: picked.copy.taken_unix,
            now: self.now,
        };
        Mark::new(of, &image).write(&p.mark)?;
        // The way to a replaced disk, before it loses the name it had.
        sync_dir(&root)?;
        sync_dir(self.data)?;
        self.done(Step::Noted)?;
        if here == Here::Disk {
            std::fs::rename(&staged, &p.live)
        } else {
            // Not a rename, which would replace what came there meanwhile.
            std::fs::hard_link(&staged, &p.live)
        }
        .with_context(|| format!("putting the disk at {live}"))?;
        done.placed = true;
        self.done(Step::Placed)?;
        self.make_durable(&p)?;
        Ok(Placed {
            bytes: image.len(),
            already: None,
        })
    }

    fn make_durable(&self, p: &Places) -> Result<()> {
        sync_dir(p.live.parent().context("a disk in no directory")?)?;
        sync_dir(self.data)
    }

    /// Remove the memory snapshot of the VM `vm`, its row first: files without a row are never resumed.
    /// Whether there was one.
    pub(super) fn forget_memory(&self, vm: &str) -> Result<bool> {
        let row = self.control.remove_snapshot_meta(vm)?;
        let dir = vm_paths::snapshots(self.data, vm);
        let files = dir.symlink_metadata().is_ok();
        remove_tree(&dir)?;
        if files && let Some(all) = dir.parent() {
            sync_dir(all)?;
        }
        Ok(row || files)
    }
}

/// How things stand for `project` when nothing was placed. `forgot`: its memory snapshot went.
pub(super) fn not_placed(project: &str, forgot: bool) -> String {
    let forgot = match forgot {
        true => " Its app slept, and will start anew instead of going on where it was.",
        false => "",
    };
    format!(
        "No disk was placed for project {project}, and one that was here is unchanged.{forgot}\n\
         Next: run this again, once what stopped it is put right."
    )
}

/// How things stand when the disk is in place and something after that failed.
pub(super) fn in_place_ending(project: &str) -> String {
    format!(
        "The disk of project {project} is in place and whole.\n\
         Next: run this again with the same copy, without --replace, which makes sure of it."
    )
}

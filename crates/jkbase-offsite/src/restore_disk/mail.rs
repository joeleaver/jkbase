//! Placing a copy of a project's mail disk (docs/managed-mailboxes-design.md §7).
//!
//! **Nothing of it may serve, or send, before its hold is through** (P0-MBX-RESTORE), whatever becomes
//! of this run, the server or the control store. So the disk itself is marked, before it is there
//! ([`jkbase_mail_disk::restore_mark`]), and then the plane's row is put into the hold. The steps, and what
//! a kill after each leaves:
//!
//! 1. The VM's memory goes, and the disk to be replaced gets a second name in the project's directory. So
//!    does the copy an upgrade kept: one that never ended may have the only good disk there. *The disk
//!    here is as it was, and boots.*
//! 2. The mark, for the very file in staging. *From here on nothing boots until this is run again.*
//! 3. What an upgrade left goes. One that never ended gives the old layers back: the copy is of a version
//!    that had passed its checks.
//! 4. The row, whose upgrade was of the disk before.
//! 5. The disk's name, in one step. *The keeper takes it through its hold.*
//!
//! The mail that came since the copy is only on the disk that was here. It is never deleted but with its
//! project or its plane.

use super::super::restore::cli::clean;
use super::super::restore::fetch::{fetch_disk, open_copy};
use super::super::restore::install::{remove_file, sync_dir};
use super::super::restore::pick::Picked;
use super::super::restore::room::Room;
use super::choose::{Back, Kind};
use super::owner::{self, Whose};
use super::place::{Done, Here, Placed, Placer, ROOT, Step, not_placed, staging};
use crate::db_backup_store::private_dir;
use anyhow::{Context, Result, bail, ensure};
use jkbase_common::storage::project_reserved_bytes;
use jkbase_common::vm_paths;
use jkbase_common::vm_role::{VmRole, vm_id};
use jkbase_control::store::{MailboxPlane, PlaneState, RestoreHold, Store, mail_disk_what};
use jkbase_mail_disk::FileIs;
use jkbase_mail_disk::places::{disk, marker, owner as disk_owner};
use jkbase_mail_disk::restore_mark::{self, Mark, STEPS_LEFT, cant_read_now, unless_damaged};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// In the project's directory, before the plane's id: a mail disk that was replaced.
const KEPT: &str = "mail-replaced-";

/// Said when a second signal ends a run while it puts a disk in place.
const HALFWAY: &str = "Stopped halfway, as by a crash: the project has the mail disk it had, if any, or \
    the copy, whole either way. Its mail server, if it still ran, may be stopped, and may not \
    start until this is run again.\n\
    Next: run this again with the same copy, without --replace. If it says that a mail disk is here, \
    that is the one from before: then add --replace. If you don't run it again, delete \
    disk-restore/.restore in the data directory: it may hold a tenant's disk.";

const NO_BIRTH: &str = "this file system keeps no birth times of files, by which a mail disk that was \
    put back is known";

const SEVERAL: &str = "that copy consists of several files, and a mail disk is one: this version can't put \
    it back whole";

/// `project`'s mailboxes, if it has any now.
pub(super) fn plane_of(control: &Store, project: &str) -> Result<Option<MailboxPlane>> {
    control.mailbox_plane(project)
}

pub(super) fn here(data: &Path, project: &str) -> Result<Here> {
    match disk(data, project).symlink_metadata() {
        Ok(md) if md.is_file() => Ok(Here::Disk),
        Ok(_) => Ok(Here::Odd),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Here::Nothing),
        Err(e) => Err(e.into()),
    }
}

/// Which copy the mail disk there is of, if this command put it there: through or not. What is damaged says
/// of no copy.
pub(super) fn back(data: &Path, plane: &MailboxPlane) -> Result<Option<Back>> {
    if here(data, &plane.project_id)? != Here::Disk {
        return Ok(None);
    }
    let unfinished = match restore_mark::unfinished(data, plane) {
        Err(e) if !cant_read_now(&e) => return Ok(None),
        asked => asked?,
    };
    if let Some(m) = unfinished {
        let placed = restore_mark::is_placed(data, &plane.project_id, &m)?;
        return Ok(placed.then_some(Back {
            record: m.record,
            taken_unix: m.taken_unix,
            restored_unix: m.restored_at / 1_000_000,
        }));
    }
    let through = unless_damaged(restore_mark::through(data, plane))?;
    Ok(through.map(|t| Back {
        record: t.record,
        taken_unix: t.taken_unix,
        restored_unix: t.restored_at / 1_000_000,
    }))
}

/// Why the mail server doesn't start on the disk that is there, unless somebody chooses a way out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Stuck {
    /// A run was cut off between the mark and the disk. `give_up`: the disk from before may serve on.
    CutShort { give_up: bool },
    /// The mark is damaged, or what tells whether its restore is through: a new restore ends that.
    Damaged,
    /// The disk has no mark, but this file, the record of its last restore, is damaged. `held`: the
    /// store says that a restore isn't through, and only that file could have told that it is.
    RecordDamaged { file: PathBuf, held: bool },
    /// This file, which says whose the disk is, names other mailboxes, or nobody: it is damaged or lost,
    /// or the disk is one of before.
    NotIts(PathBuf),
}

impl Stuck {
    /// The project's line, with the ways out.
    pub(super) fn said(&self, project: &str) -> String {
        let anew = format!("--project {project} --mail --newest --replace");
        let down = "and its mail server doesn't start";
        match self {
            Stuck::CutShort { give_up } => format!(
                "Project {project}: passed over, putting its mail disk back was CUT SHORT, {down}. Finish \
                 it: {anew}.{}",
                match give_up {
                    true => format!(
                        " Or keep the disk from before, if no copy is to be had: --project {project} \
                         --mail --give-up."
                    ),
                    false =>
                        " The disk that is here can't be given instead: it isn't known to be fit."
                            .into(),
                }
            ),
            Stuck::Damaged => format!(
                "Project {project}: passed over, the mark beside its mail disk is DAMAGED, {down}: it may \
                 say that a restore was cut short. Put a copy back: {anew}."
            ),
            Stuck::RecordDamaged { file, held: false } => format!(
                "Project {project}: passed over, the record of the last restore of its mail disk is \
                 DAMAGED, {down}. The disk has no mark of a restore that is outstanding, so nothing is \
                 wrong with it: {}.",
                move_away(file)
            ),
            Stuck::RecordDamaged { file, held: true } => format!(
                "Project {project}: passed over, the record of the last restore of its mail disk is \
                 DAMAGED, {down}. The store says that a restore isn't through, and only that record could \
                 tell whether its mail server has run since. {}",
                held_way_out(project, file)
            ),
            Stuck::NotIts(file) => format!(
                "Project {project}: passed over, {down}: {}",
                not_its(project, file)
            ),
        }
    }
}

/// Without the record all steps are done again: right for a disk that never served, and not for another.
fn held_way_out(project: &str, record: &Path) -> String {
    format!(
        "If it has, don't move the record away: the letters written since that still wait would be \
         cancelled. Put a copy back instead, which keeps the disk that is here: --project {project} \
         --mail --newest --replace. If it surely hasn't, {}, once its steps are done.",
        move_away(record)
    )
}

/// Nothing here may guess whose mail that is, so a person does, and nothing is deleted.
fn not_its(project: &str, marker: &Path) -> String {
    let all = marker.with_extension("*");
    format!(
        "{} is DAMAGED, missing, or of other mailboxes, so nobody can tell whose the mail disk is. If those \
         mailboxes were deleted, the server removes their files when it starts. Else, with the server \
         stopped, move {} away, all of them, and keep them; then put a copy back: --project {project} \
         --mail --newest",
        marker.display(),
        all.display()
    )
}

fn move_away(record: &Path) -> String {
    format!(
        "move {} away, with the server stopped, and it starts as any other",
        record.display()
    )
}

/// What keeps the mail server of `plane` down though a disk may be there. `Err`: it can't be read now.
pub(super) fn stuck(data: &Path, plane: &MailboxPlane) -> Result<Option<Stuck>> {
    let project = &plane.project_id;
    if disk_owner(data, project)?.as_deref() != Some(&plane.mbx_id) {
        return Ok(Some(Stuck::NotIts(marker(data, project))));
    }
    match restore_mark::unfinished(data, plane) {
        Ok(Some(m)) if restore_mark::is_placed(data, project, &m)? => Ok(None),
        Ok(Some(_)) => Ok(Some(Stuck::CutShort {
            give_up: restore_mark::fit_now(data, plane)?,
        })),
        Ok(None) => match restore_mark::through(data, plane) {
            Ok(_) => Ok(None),
            Err(e) if cant_read_now(&e) => Err(e),
            Err(_) => Ok(Some(Stuck::RecordDamaged {
                file: restore_mark::through_path(data, project),
                held: plane.in_restore(),
            })),
        },
        Err(e) if cant_read_now(&e) => Err(e),
        Err(_) => Ok(Some(Stuck::Damaged)),
    }
}

/// Give up a restore that was cut short, and use the disk from before on, which never got it.
pub(super) fn give_up(control: &Store, data: &Path, project: &str, now: u64) -> Result<()> {
    let plane = plane_of(control, project)?;
    let plane = plane.with_context(|| format!("project {project} has no mailboxes"))?;
    let only_a_copy = "Only a copy helps: --newest or --record, with --replace, which keeps the disk that \
        is here";
    match stuck(data, &plane)? {
        Some(Stuck::CutShort { give_up: true }) => {}
        Some(Stuck::CutShort { give_up: false }) => bail!(
            "the mail disk {project} has here isn't known to be fit to serve: there was none, or it was in \
             the middle of an upgrade or of an earlier restore, or it isn't surely the one that was here \
             then, as after the data directory was copied. {only_a_copy}"
        ),
        Some(Stuck::Damaged) => bail!(
            "the mark beside the mail disk of {project} is damaged, so it isn't known to be fit to serve. \
             {only_a_copy}"
        ),
        Some(Stuck::RecordDamaged { file, held }) => bail!(
            "there is none to give up: only the record of the last restore of {project}'s mail disk is \
             damaged. {}",
            match held {
                true => held_way_out(project, &file),
                false => format!("Instead, {}", move_away(&file)),
            }
        ),
        Some(Stuck::NotIts(file)) => bail!("{}", not_its(project, &file)),
        None => bail!(
            "no restore of the mail disk of {project} was cut short: there is none to give up"
        ),
    }
    let mark = restore_mark::unfinished(data, &plane)?.context("its mark is gone")?;
    let p = MailPlaces::of(data, project);
    if half_upgraded(&plane, &p.live)? {
        // It was proven, or the disk wouldn't count as fit: the run took that away with what the upgrade left, and
        // was cut off before the row knew. An undo would look for the copy, which has another name.
        p.end_upgrade(false)?;
        hold(control, &plane, &mark, now)?;
    }
    // The row first: until the mark goes, nothing boots.
    control.give_up_mail_restore(project, &plane.mbx_id, mark.restored_at, now)?;
    restore_mark::give_up(data, &plane)?;
    p.tidy()
}

/// What to know of `project`'s mailboxes now that a copy is their disk. `Err`: the same, when it can't be
/// found out.
pub(super) fn after(control: &Store, project: &str) -> Result<String, String> {
    let plane = match plane_of(control, project) {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(format!("{project}: it has no mailboxes.")),
        Err(e) => {
            return Err(format!(
                "{project}: how its mailboxes stand now can't be read ({}). The mark beside the disk keeps \
                 its mail server down all the same.",
                clean(&format!("{e:#}"))
            ));
        }
    };
    if !plane.in_restore() {
        return Ok(format!(
            "{project}: that restore is through already, and its mail server may run."
        ));
    }
    let but = match plane.state {
        PlaneState::Off => " Its mailboxes are also switched off.",
        PlaneState::Revoked => " Its mailboxes are also revoked.",
        _ => "",
    };
    Ok(format!(
        "{project}: its mailboxes are on hold, for {STEPS_LEFT}. Mail that arrives waits, and nobody \
         can read or send any.{but}"
    ))
}

/// What the operator has to know of the disks kept of `project`, of which there are some.
pub(super) fn room_taken(control: &Store, data: &Path, project: &str) -> String {
    let mut said = String::from(
        "  They count in the project's storage at their full size, and none can be given up before the \
         restore is through. Over its quota, a project can store nothing more, and no deploy that grows \
         goes through.",
    );
    let has = project_reserved_bytes(data, project);
    // What isn't known is left out: the disk is in place whatever the quota is.
    if let Ok(quota) = control.get_quota(project)
        && has > quota.storage_bytes_max
    {
        let most = quota.storage_bytes_max;
        said += &format!(
            "\n  PROJECT {project} IS OVER ITS STORAGE QUOTA: {has} bytes, of {most}. To raise it until \
             then: jkbase quota --project {project} --set-storage-gib <GiB>, with the operator's token."
        );
    }
    said
}

/// The mail disks of `project` kept in `own`, by name: of the plane `mbx_id`, or of all.
pub(super) fn kept(own: &Path, mbx_id: Option<&str>) -> Result<Vec<PathBuf>> {
    let start = match mbx_id {
        Some(id) => format!("{KEPT}{id}-"),
        None => KEPT.to_string(),
    };
    let entries = match std::fs::read_dir(own) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        d => d.with_context(|| own.display().to_string())?,
    };
    let mut out = Vec::new();
    for e in entries {
        let e = e?;
        if e.file_name().to_string_lossy().starts_with(&start) {
            out.push(e.path());
        }
    }
    out.sort();
    Ok(out)
}

/// The plane `mbx_id` is deleted, and so is all of its mail: the disks kept of it too, for good.
pub fn remove_kept(data: &Path, project: &str, mbx_id: &str) -> Result<()> {
    let own = data.join(ROOT).join(project);
    let kept = kept(&own, Some(mbx_id))?;
    for k in &kept {
        remove_file(k)?;
    }
    match kept.is_empty() {
        true => Ok(()),
        false => sync_dir(&own),
    }
}

/// Give `image` a second name in `own`.
fn keep(own: &Path, image: &Path, mbx_id: &str, now: u64, of: &str) -> Result<()> {
    for n in 0..1000 {
        let more = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let to = own.join(format!("{KEPT}{mbx_id}-{now}{of}{more}.img"));
        match std::fs::hard_link(image, &to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) if e.kind() == ErrorKind::NotFound && !image.try_exists()? => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("keeping {}", to.display())),
        }
    }
    bail!("{} is full of replaced disks", own.display())
}

/// Where a mail disk and what goes with it are.
struct MailPlaces {
    live: PathBuf,
    own: PathBuf,
    image: PathBuf,
}

impl MailPlaces {
    fn of(data: &Path, project: &str) -> Self {
        Self {
            live: disk(data, project),
            own: data.join(ROOT).join(project),
            image: vm_paths::metadata_image(data, &vm_id(project, VmRole::Mail)),
        }
    }

    /// Take away the second names a run that was cut off gave to files that are still in their places.
    fn tidy(&self) -> Result<()> {
        let is = |p: &Path| p.symlink_metadata().ok().map(|m| (m.dev(), m.ino()));
        let in_place = [is(&self.live), is(&vm_paths::kept(&self.live))];
        for k in kept(&self.own, None)? {
            let it = is(&k);
            if it.is_some() && in_place.contains(&it) {
                remove_file(&k)?;
            }
        }
        owner::drop_if_bare(&self.own)
    }

    /// Remove what an upgrade left, whose disk has another name by now. `back`: to the layers of before.
    fn end_upgrade(&self, back: bool) -> Result<()> {
        let old_image = vm_paths::kept(&self.image);
        if back && old_image.try_exists()? {
            std::fs::rename(&old_image, &self.image).context("putting the old layers back")?;
        }
        for gone in [
            vm_paths::kept(&self.live),
            vm_paths::kept_part(&self.live),
            old_image,
            // Last: it says that the layers there stay.
            vm_paths::proven(&self.live),
        ] {
            remove_file(&gone)?;
        }
        for dir in [&self.live, &self.image].map(|p| p.parent()) {
            if let Some(dir) = dir.filter(|d| d.exists()) {
                sync_dir(dir)?;
            }
        }
        Ok(())
    }
}

/// Whether an upgrade of `plane` never ended and its version isn't proven: disk and layers there may be
/// the new version's.
fn half_upgraded(plane: &MailboxPlane, live: &Path) -> Result<bool> {
    let changed = plane.upgrade.as_ref().is_some_and(|u| u.copy_ino.is_some());
    Ok(plane.in_upgrade() && changed && !vm_paths::proven(live).try_exists()?)
}

/// Put the row into the hold. No server runs, so no undo of an upgrade does; and what one kept has
/// another name by now, so the record of it goes too.
fn hold(control: &Store, plane: &MailboxPlane, m: &Mark, now: u64) -> Result<()> {
    let (project, id) = (&plane.project_id, &plane.mbx_id);
    let held = control
        .hold_restored_mail(project, id, m.restored_at, m.taken_unix, now)
        .context("putting the mailboxes on hold")?;
    match held {
        RestoreHold::Held(plane) => {
            control.mail_upgrade_copy_gone(&plane)?;
            Ok(())
        }
        RestoreHold::Through(_) => {
            bail!("the store says that this very restore is through already")
        }
    }
}

impl Placer<'_> {
    /// As [`Placer::steps`], for a mail disk.
    pub(super) async fn mail_steps(
        &self,
        picked: &Picked,
        replace: bool,
        done: &mut Done,
    ) -> Result<Placed> {
        let (pid, record) = (picked.project.id.as_str(), &picked.copy.record.name);
        let generation = &picked.project.generation;
        let plane = plane_of(self.control, pid)?
            .with_context(|| format!("project {pid} has no mailboxes"))?;
        let row = self.control.get_backup_item(&picked.item)?;
        ensure!(
            plane.generation == *generation
                && row.is_some_and(|r| r.what == mail_disk_what(&plane.mbx_id)
                    && r.project_generation == *generation),
            "that copy is of other mailboxes than {pid} has now: its mail goes to nobody else"
        );
        ensure!(
            plane.state != PlaneState::Unknown,
            "a newer version of the server wrote how the mailboxes of {pid} stand: run that one's command"
        );
        // The host key's way knows the parts of a copy only by its index.
        ensure!(picked.copy.index_seq.is_none(), "{SEVERAL}");
        let p = MailPlaces::of(self.data, pid);
        let live = p.live.display();
        let here = here(self.data, pid)?;
        match disk_owner(self.data, pid)? {
            Some(id) => ensure!(
                id == plane.mbx_id,
                "the files of other mailboxes ({id}) are in the places of {pid}'s: start the server \
                 once, which removes them if they were deleted"
            ),
            None => ensure!(
                here == Here::Nothing && !vm_paths::kept(&p.live).try_exists()?,
                "{live} doesn't say whose mail it is: see what it is, and move it away"
            ),
        }
        match here {
            Here::Nothing => {}
            Here::Odd | Here::Legacy => {
                bail!("{live} is no file: see what it is, and move it away")
            }
            Here::Disk if replace => {}
            Here::Disk => match back(self.data, &plane)? {
                Some(b) if b.record == *record => {
                    // The run that put it there may have ended before this.
                    self.mail_durable(&p)?;
                    if let Some(m) = restore_mark::unfinished(self.data, &plane)? {
                        hold(self.control, &plane, &m, self.now)?;
                    }
                    return Ok(Placed {
                        bytes: p.live.metadata()?.len(),
                        already: Some(b.restored_unix),
                    });
                }
                _ => bail!(
                    "project {pid} has a mail disk here ({live}). To put the copy in its place, add \
                     --replace: the one that is here is kept, and its VM, if it still runs, is stopped"
                ),
            },
        }
        let vm = vm_id(pid, VmRole::Mail);
        let replace = replace && here == Here::Disk;
        self.ensure_can_be_freed(&vm, &p.live, replace)?;
        if replace {
            self.ensure_could_boot(&plane, &p)?;
        }
        owner::claim(&p.own, pid, generation)?;
        p.tidy()?;
        let root = self.directories()?;
        let staging = staging(self.data);
        self.interrupt
            .staging(&staging, self.nothing_placed(pid, false));
        private_dir(&staging)?;
        // Before hours of fetching: the file system is the same.
        (self.born)(&staging.metadata()?).context(NO_BIRTH)?;
        let (main, whole, _) = open_copy(self.control, self.s3, self.opener, picked).await?;
        ensure!(whole.is_none_or(|r| r.files.len() == 1), "{SEVERAL}");
        let staged = staging.join("disk.img");
        let room = Room::new(self.disk, &root)?;
        fetch_disk(self.s3, &main, &staging, &staged, room).await?;
        let image = staged.metadata()?;
        let file = (self.born)(&image).context(NO_BIRTH)?;
        self.done(Step::Fetched)?;
        // That can take hours.
        // Read again below, after what may change it. What can't be read is to be found out while the
        // VM still runs.
        self.before(&plane, &p.live, here)?;
        self.restored_at(&plane)?;
        self.free(&vm, &p.live, replace, HALFWAY, done).await?;
        done.forgot = self.forget_memory(&vm)?;
        self.done(Step::Forgot)?;
        private_dir(&p.own)?;
        owner::record(&p.own, pid, generation)?;
        sync_dir(&root)?;
        self.done(Step::Owned)?;
        keep(&p.own, &p.live, &plane.mbx_id, self.now, "")?;
        let of_upgrade = vm_paths::kept(&p.live);
        keep(&p.own, &of_upgrade, &plane.mbx_id, self.now, "-upgrade")?;
        // The way to them, before they lose the names they had.
        for dir in [p.own.as_path(), &root, self.data] {
            sync_dir(dir)?;
        }
        self.done(Step::Kept)?;
        let (half, before, fit_before) = self.before(&plane, &p.live, here)?;
        let mark = Mark {
            restored_at: self.restored_at(&plane)?,
            taken_unix: picked.copy.taken_unix,
            record: record.clone(),
            file,
            before,
            fit_before,
        };
        restore_mark::put(self.data, &plane, &mark)?;
        if restore_mark::through(self.data, &plane).is_err_and(|e| !cant_read_now(&e)) {
            // It would keep this one from ever being through.
            restore_mark::remove(self.data, pid)?;
        }
        self.mail_durable(&p)?;
        self.done(Step::Noted)?;
        p.end_upgrade(half && !fit_before)?;
        self.done(Step::Cleared)?;
        hold(self.control, &plane, &mark, self.now)?;
        self.done(Step::Held)?;
        if here == Here::Disk {
            std::fs::rename(&staged, &p.live)
        } else {
            // Not a rename, which would replace what came there meanwhile.
            std::fs::hard_link(&staged, &p.live)
        }
        .with_context(|| format!("putting the disk at {live}"))?;
        done.placed = true;
        self.done(Step::Placed)?;
        self.mail_durable(&p)?;
        Ok(Placed {
            bytes: image.len(),
            already: None,
        })
    }

    /// The disk that is here serves, so it gives way to none whose mail server couldn't start. A lost one is
    /// put back all the same: its layers may come later.
    fn ensure_could_boot(&self, plane: &MailboxPlane, p: &MailPlaces) -> Result<()> {
        let (half, _, fit) = self.before(plane, &p.live, Here::Disk)?;
        let old = vm_paths::kept(&p.image);
        // As [`MailPlaces::end_upgrade`] leaves it.
        let image = match half && !fit && old.try_exists()? {
            true => &old,
            false => &p.image,
        };
        let layers = self.data.join("baselayers");
        let may = self.source.may_restore(&layers, image, &plane.project_id);
        may.context(
            "its mail server couldn't start on the copy, so the disk that is here stays. Ship a mail layer \
             it may run, or give this command the server's JKBASE_MAIL_SOURCE_TEMPLATE, \
             JKBASE_MAIL_UNPUBLISHED_SOURCE and JKBASE_MAIL_SOURCE_ON_REQUEST",
        )
    }

    /// Whether the disk that is here is half upgraded, which file it is, and whether it is fit to serve on.
    fn before(
        &self,
        plane: &MailboxPlane,
        live: &Path,
        here: Here,
    ) -> Result<(bool, Option<FileIs>, bool)> {
        // A mark that is there told it already: since then a run may have taken away what proved it.
        let told = unless_damaged(restore_mark::unfinished(self.data, plane))?.is_some();
        let half = half_upgraded(plane, live)?;
        Ok(match here {
            Here::Disk => (
                half,
                FileIs::of(&live.symlink_metadata()?),
                (told || !half) && restore_mark::fit_now(self.data, plane)?,
            ),
            _ => (half, None, false),
        })
    }

    /// Later than any restore that disk or store know of, though the clock was set back.
    fn restored_at(&self, plane: &MailboxPlane) -> Result<u64> {
        // What can't be read says nothing: a new restore is the way out of it.
        let marked = unless_damaged(restore_mark::unfinished(self.data, plane))?;
        let marked = marked.map(|m| m.restored_at);
        let through = unless_damaged(restore_mark::through(self.data, plane))?;
        let through = through.map(|t| t.restored_at);
        let last = marked.max(through).map_or(0, |l| l.saturating_add(1));
        let now = self.now.saturating_mul(1_000_000);
        Ok(plane.next_restored_at(now).max(last))
    }

    fn mail_durable(&self, p: &MailPlaces) -> Result<()> {
        let disks = p.live.parent().context("a disk in no directory")?;
        sync_dir(disks)?;
        sync_dir(&vm_paths::root(self.data, VmRole::Mail))?;
        sync_dir(self.data)
    }

    /// After an error: as [`super::place::Places::tidy`]. A mark stays, and forbids to boot.
    pub(super) fn mail_tidy(&self, project: &str) -> Result<()> {
        let Some(generation) = self.control.project_generation(project)? else {
            return Ok(());
        };
        let p = MailPlaces::of(self.data, project);
        match owner::whose(&p.own, project, &generation)? {
            Whose::Nobodys | Whose::Theirs => p.tidy(),
            Whose::Formers | Whose::Unknown => Ok(()),
        }
    }

    /// How things stand for `project` if nothing was placed. `forgot`: its memory went.
    pub(super) fn nothing_placed(&self, project: &str, forgot: bool) -> String {
        match self.kind {
            Kind::App => not_placed(project, forgot),
            Kind::Mail => not_yet(self.control, self.data, project, forgot),
        }
    }
}

/// How things stand while no mail disk was placed for `project`, by what its files say.
/// `forgot`: its memory went.
pub(super) fn not_yet(control: &Store, data: &Path, project: &str, forgot: bool) -> String {
    let stuck = plane_of(control, project).and_then(|p| p.map_or(Ok(None), |p| stuck(data, &p)));
    let now = match stuck {
        Ok(None | Some(Stuck::RecordDamaged { .. } | Stuck::NotIts(_))) => {
            "and one that was here is unchanged"
        }
        Ok(Some(Stuck::CutShort { give_up: true })) => {
            "and the one that was here is unchanged, but its mail server doesn't start until a copy is \
             in place, or --mail --project <id> --give-up says that the one from before is to serve on. \
             An upgrade that hadn't ended is over"
        }
        Ok(Some(Stuck::CutShort { give_up: false } | Stuck::Damaged)) => {
            "and one that was here is unchanged, but its mail server doesn't start until a copy is in \
             place. An upgrade that hadn't ended is over"
        }
        Err(_) => "and one that was here may not start until a copy is in place",
    };
    let forgot = match forgot {
        true => " Its mail server slept, and will start anew instead of going on where it was.",
        false => "",
    };
    format!(
        "No mail disk was placed for project {project}, {now}.{forgot}\n\
         Next: run this again, once what stopped it is put right."
    )
}

/// How things stand when the disk is in place and something after that failed.
pub(super) fn mail_in_place_ending(project: &str) -> String {
    format!(
        "The mail disk of project {project} is in place and whole, and its mailboxes are on hold.\n\
         Next: run this again with the same copy, without --replace, which makes sure of it."
    )
}

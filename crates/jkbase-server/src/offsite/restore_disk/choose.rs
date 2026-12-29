//! Which copy of a disk to put back: from the catalogue's rows, which are ours, never from what a
//! copy says.
//!
//! **A former generation's copy goes nowhere, whoever owned it** (P0-RST-1, stricter than for a
//! database): a disk isn't imported by the new project's app but becomes it, secrets and all.

use super::super::restore::pick::{Picked, absent, checked, owned, registered};
use super::mail::{self, Stuck};
use super::mark;
use super::place::{Here, Places};
use anyhow::{Context, Result, bail, ensure};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_control::store::{
    Absence, BackupCopy, BackupItem, Project, Store, is_to_come, mail_disk_what,
};
use std::collections::HashSet;
use std::path::Path;

/// Which of a project's disks this is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    App,
    /// Its mail server's.
    Mail,
}

impl Kind {
    fn item(self) -> ItemKind {
        match self {
            Kind::App => ItemKind::Disk,
            Kind::Mail => ItemKind::Mail,
        }
    }

    pub(super) fn disk(self) -> &'static str {
        match self {
            Kind::App => "disk",
            Kind::Mail => "mail disk",
        }
    }
}

/// What a copy is to the project registered under its name now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Whose {
    /// Of its disk, whose backups are on.
    Current,
    /// Of its disk, from before its backups were turned off.
    Off,
    /// Of a deleted project's.
    Former,
    /// Of mailboxes the project had, and deleted.
    FormerMail,
}

pub(super) struct Found {
    id: ItemId,
    item: BackupItem,
    pub(super) copy: BackupCopy,
    pub(super) whose: Whose,
    /// What another copy of the same file was found to be.
    file: Option<&'static str>,
}

/// Sectors: what a loop device can hold.
const SECTOR: u64 = 512;

impl Found {
    fn bad(&self) -> bool {
        self.copy.verdict.is_some_and(|v| !v.good)
    }

    /// It, or another copy of the same file.
    fn known_bad(&self) -> bool {
        self.bad() || self.file == Some(FILE_BAD)
    }

    fn possible(&self) -> bool {
        let size = self.copy.main.as_ref().map_or(0, |m| m.data_size);
        size > 0 && size.is_multiple_of(SECTOR)
    }

    /// What is known of it, for one that is taken: [`checked`], or what is known of its file.
    fn said(&self) -> &'static str {
        match self.file {
            Some(why) if !self.bad() && absent(&self.copy).is_none() => why,
            _ => checked(&self.copy),
        }
    }

    /// Why it isn't taken unasked, if it isn't.
    pub(super) fn unfit(&self, now: u64) -> Option<&'static str> {
        if self.bad() {
            Some("found BAD")
        } else if let Some(why) = absent(&self.copy).or(self.file) {
            Some(why)
        } else if is_to_come(self.copy.taken_unix, now) {
            Some("dated in the future")
        } else if !self.possible() {
            Some("of no size a disk can have")
        } else {
            None
        }
    }
}

const FILE_BAD: &str = "found BAD, as another copy of the same file";
const FILE_GONE: &str = "GONE or may be, as another copy of the same file";

/// `project`'s disk copies of every incarnation, oldest first.
pub(super) fn copies(control: &Store, project: &str, kind: Kind) -> Result<Vec<Found>> {
    let generation = control.project_generation(project)?;
    let mail = match kind {
        Kind::App => None,
        Kind::Mail => mail::plane_of(control, project)?.map(|p| mail_disk_what(&p.mbx_id)),
    };
    let mut out = Vec::new();
    for (id, item) in control.list_backup_items_of(project, kind.item())? {
        let whose = if generation.as_ref() != Some(&item.project_generation) {
            Whose::Former
        } else if kind == Kind::Mail && mail.as_ref() != Some(&item.what) {
            Whose::FormerMail
        } else if item.retired_unix.is_some() {
            Whose::Off
        } else {
            Whose::Current
        };
        let all = control.list_backup_copies(&id)?;
        // An unchanged disk has many copies of one file, and the keeper checks one of them
        // (`Store::fit_disk_copy`).
        let (mut bad, mut gone) = (HashSet::new(), HashSet::new());
        for c in &all {
            let Some(file) = c.main.as_ref().map(|m| m.file_id.clone()) else {
                continue;
            };
            if c.verdict.is_some_and(|v| !v.good) {
                bad.insert(file);
            } else if c.absent.is_some_and(|a| a.why == Absence::FileMissing) {
                gone.insert(file);
            }
        }
        for copy in all {
            let file = copy.main.as_ref().map(|m| &m.file_id);
            let known = match file {
                Some(f) if bad.contains(f) => Some(FILE_BAD),
                Some(f) if gone.contains(f) => Some(FILE_GONE),
                _ => None,
            };
            out.push(Found {
                id,
                item: item.clone(),
                copy,
                whose,
                file: known,
            });
        }
    }
    out.sort_by_key(|f| f.copy.taken_unix);
    Ok(out)
}

/// Whether the copy of `project`'s disk whose record is named `record` is in the catalogue with
/// nothing found wrong with what it holds. One that is gone since still held it.
pub(in crate::offsite) fn none_found_bad(
    control: &Store,
    project: &str,
    record: &str,
) -> Result<bool> {
    let found = copies(control, project, Kind::App)?;
    let mut of = found.iter().filter(|f| f.copy.record.name == record);
    Ok(of.next().is_some_and(|f| !f.known_bad()))
}

/// What there is to put back of a disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::offsite) enum Offer {
    /// What `--all` takes, if the disk isn't here.
    Unasked,
    /// Only what the operator names with `--record`.
    ByRecord,
    Nothing,
}

pub(in crate::offsite) fn offer(control: &Store, project: &str, now: u64) -> Result<Offer> {
    let mut found = copies(control, project, Kind::App)?;
    found.retain(|f| f.whose != Whose::Former && f.possible());
    let unasked = |f: &Found| f.whose == Whose::Current && f.unfit(now).is_none();
    Ok(if found.iter().any(unasked) {
        Offer::Unasked
    } else if found.is_empty() {
        Offer::Nothing
    } else {
        Offer::ByRecord
    })
}

/// The copy whose record is named `record`. One known bad only with `accept_bad`.
pub(super) fn by_record(
    control: &Store,
    project: &str,
    kind: Kind,
    record: &str,
    accept_bad: bool,
) -> Result<Newest> {
    let to = registered(control, project)?;
    let found = copies(control, project, kind)?
        .into_iter()
        .find(|f| f.copy.record.name == record)
        .with_context(|| {
            format!(
                "the catalogue has no {} copy {record:?} of {project}; run without --record for \
                 the list",
                kind.disk()
            )
        })?;
    ensure!(
        found.whose != Whose::Former,
        "that copy is of a deleted project of this name: its disk goes to no other project"
    );
    ensure!(
        found.whose != Whose::FormerMail,
        "that copy is of mailboxes that were deleted: their mail goes to no others"
    );
    ensure!(
        found.possible(),
        "that copy is of no size a disk can have: choose another"
    );
    ensure!(
        accept_bad || !found.known_bad(),
        "that copy, or another of the same file, was checked and found BAD: choose another, or add \
         --accept-bad to try it anyway"
    );
    Ok(Newest {
        known: found.said(),
        picked: owned(to, (found.id, found.item, found.copy))?,
        passed_over: Vec::new(),
    })
}

/// The copy to put back: the newest to be had without a choice, or the one that was named.
pub(super) struct Newest {
    pub(super) picked: Picked,
    /// What is known of it.
    pub(super) known: &'static str,
    /// The newer ones passed over, newest first: the record's name, and why.
    pub(super) passed_over: Vec<(String, &'static str)>,
}

/// The newest copy of `project`'s disk that nothing is known against. Not of one from before its
/// backups were turned off: the owner may have meant that data to go.
pub(super) fn newest(control: &Store, project: &str, kind: Kind, now: u64) -> Result<Newest> {
    let to = registered(control, project)?;
    let mut found = copies(control, project, kind)?;
    found.retain(|f| f.whose == Whose::Current);
    let disk = kind.disk();
    ensure!(
        !found.is_empty(),
        "the catalogue has no copy of {project}'s {disk} since its backups were last turned on; run \
         with only --project for a list of all there are"
    );
    let mut passed_over = Vec::new();
    while let Some(f) = found.pop() {
        match f.unfit(now) {
            Some(why) => passed_over.push((f.copy.record.name, why)),
            None => {
                return Ok(Newest {
                    known: f.said(),
                    picked: owned(to, (f.id, f.item, f.copy))?,
                    passed_over,
                });
            }
        }
    }
    bail!(
        "nothing can be relied on of the copies of {project}'s {disk}: each was found BAD, is gone or \
         may be, or can't be what it says. List them with only --project, and choose one with \
         --record"
    )
}

/// Which copy a disk is, and since when.
pub(super) struct Back {
    pub(super) record: String,
    pub(super) taken_unix: u64,
    pub(super) restored_unix: u64,
}

/// If this command put the disk there that `project` has now.
pub(super) fn back(
    control: &Store,
    data: &Path,
    project: &str,
    kind: Kind,
) -> Result<Option<Back>> {
    if kind == Kind::Mail {
        let plane = mail::plane_of(control, project)?;
        return plane.map_or(Ok(None), |p| mail::back(data, &p));
    }
    Ok(mark::restored(data, control, project)?.map(|m| Back {
        record: m.record,
        taken_unix: m.taken_unix,
        restored_unix: m.restored_unix,
    }))
}

pub(super) fn here(data: &Path, project: &str, kind: Kind) -> Result<Here> {
    match kind {
        Kind::App => Places::of(data, project)?.here(),
        Kind::Mail => mail::here(data, project),
    }
}

/// How things stand with a project's disk.
pub(super) enum Stands {
    /// There is none, and there are copies.
    Lost,
    /// There is one; if this command put it there, of which copy.
    Here(Option<Back>),
    /// A mail disk is there, but its mail server doesn't start.
    Stuck(Stuck),
    /// There is none, nor a copy `--all` would take, and why.
    NoCopy(&'static str),
}

/// Every registered project whose disk is lost or has copies, by id. What can't be found out of one is
/// said of that one, and keeps no other from its disk.
pub(super) fn standings(
    control: &Store,
    data: &Path,
    kind: Kind,
) -> Result<Vec<(String, Result<Stands>)>> {
    let mut out = Vec::new();
    for p in control.list_projects()? {
        if let Some(s) = stands(control, data, &p, kind).transpose() {
            out.push((p.id, s));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// `None`: it has no disk, and none to miss.
fn stands(control: &Store, data: &Path, p: &Project, kind: Kind) -> Result<Option<Stands>> {
    let stuck = match kind {
        Kind::App => None,
        Kind::Mail => match mail::plane_of(control, &p.id)? {
            // One whose mail server never ran has no disk to lose.
            Some(plane) if plane.vm_recorded => mail::stuck(data, &plane)?,
            _ => return Ok(None),
        },
    };
    let found = copies(control, &p.id, kind)?;
    let has = |w: Whose| found.iter().any(|f| f.whose == w);
    if here(data, &p.id, kind)? != Here::Nothing {
        if let Some(s) = stuck {
            return Ok(Some(Stands::Stuck(s)));
        }
        let mark = back(control, data, &p.id, kind)?;
        let known = mark.is_some() || has(Whose::Current);
        return Ok(known.then_some(Stands::Here(mark)));
    }
    // Without a disk, whatever a mark says, a copy is what it lacks.
    if has(Whose::Current) {
        return Ok(Some(Stands::Lost));
    }
    let on = |i: &BackupItem| {
        i.retired_unix.is_none() && Some(&i.project_generation) == p.generation.as_ref()
    };
    let items = control.list_backup_items_of(&p.id, kind.item())?;
    let why = if items.iter().any(|(_, i)| on(i)) {
        "its backups are on, but no copy was taken yet"
    } else if has(Whose::Off) {
        "its backups were turned off: an older copy only with --record"
    } else {
        "its backups are off"
    };
    Ok(Some(Stands::NoCopy(why)))
}

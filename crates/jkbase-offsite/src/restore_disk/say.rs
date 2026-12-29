//! What `restore-disk` prints of a project's disk: how it stands, its copies, and what became of it.

use super::super::restore::by_hand::say_passed_over;
use super::super::restore::cli::{ONLY_KNOWN, age, utc};
use super::super::restore::pick::{checked, registered};
use super::choose::{self, Kind, Newest, Stands};
use super::mail;
use super::owner::{self, Whose};
use super::place::{Here, Placed, Placer, Places};
use anyhow::Result;
use jkbase_control::store::Store;
use std::io::Write;
use std::path::Path;

pub(super) fn report(
    out: &mut dyn Write,
    placer: &Placer<'_>,
    Newest {
        picked,
        known,
        passed_over,
    }: &Newest,
    placed: &Placed,
) -> Result<()> {
    let (project, copy) = (&picked.project.id, &picked.copy);
    match placed.already {
        Some(at) => writeln!(
            out,
            "Project {project}: this copy is already its disk, put there {}. What was \
             written since is on it. To have it as it was copied once more, add --replace.",
            utc(at)
        )?,
        None => writeln!(
            out,
            "Project {project}: its {} is in place, {} bytes.",
            placer.kind.disk(),
            placed.bytes
        )?,
    }
    writeln!(
        out,
        "  The copy was taken {}, {} ago ({known}).",
        utc(copy.taken_unix),
        age(placer.now.saturating_sub(copy.taken_unix)),
    )?;
    say_passed_over(out, project, passed_over)?;
    say_kept(out, placer.control, placer.data, project, placer.kind)
}

/// Name the disks that were replaced: only those of the project there is now.
fn say_kept(
    out: &mut dyn Write,
    control: &Store,
    data: &Path,
    project: &str,
    kind: Kind,
) -> Result<()> {
    let p = Places::of(data, project)?;
    let Some(generation) = control.project_generation(project)? else {
        return Ok(());
    };
    match owner::whose(&p.own, project, &generation)? {
        Whose::Nobodys => return Ok(()),
        Whose::Theirs => {}
        Whose::Formers => {
            writeln!(
                out,
                "  What a deleted project of this name left is still here, and isn't this one's: the \
                 server deletes it at its next start."
            )?;
            return Ok(());
        }
        Whose::Unknown => {
            writeln!(out, "  {}.", owner::unknown(&p.own))?;
            return Ok(());
        }
    }
    let kept = match kind {
        Kind::App => p.kept()?,
        Kind::Mail => mail::kept(&p.own, None)?,
    };
    if kind == Kind::Mail {
        for k in &kept {
            writeln!(
                out,
                "  A disk it had before is kept: {}. Once nobody needs it and the restore is through: \
                 jkbase mail admin give-up-disk {project} {}",
                k.display(),
                k.file_name().unwrap_or_default().to_string_lossy()
            )?;
        }
        if !kept.is_empty() {
            writeln!(out, "{}", mail::room_taken(control, data, project))?;
        }
        return Ok(());
    }
    for k in kept {
        writeln!(
            out,
            "  A disk it had before is kept: {}. Nothing deletes it but the project's end: do so \
             yourself once nobody needs it.",
            k.display()
        )?;
    }
    Ok(())
}

/// What to do once the disks of `placed` are in place; `after` is what to know of each, if anything.
pub(super) fn next(kind: Kind, placed: &[&str], after: &[String]) -> String {
    let said = format!("\nIn place: {}.\n", placed.join(", "));
    match kind {
        Kind::App => {
            said + "An app starts anew from its disk, which is as if the power had failed when the copy was \
                 taken. On a machine restore-control was run on, it does once it has been deployed again. \
                 Managed databases that aren't on it: jkbase-server restore-db, next.\n"
        }
        Kind::Mail => said + &after.join("\n") + "\n",
    }
}

pub(super) fn none_lost(out: &mut dyn Write, kind: Kind) -> Result<()> {
    writeln!(
        out,
        "No project without a {} is known to have a copy of one. {ONLY_KNOWN}",
        kind.disk()
    )?;
    Ok(())
}

/// One project's line, for one whose disk this command would not put back unasked.
pub(super) fn say(
    out: &mut dyn Write,
    project: &str,
    stands: &Stands,
    kind: Kind,
    now: u64,
) -> Result<()> {
    let (disk, flag) = match kind {
        Kind::App => (kind.disk(), ""),
        Kind::Mail => (kind.disk(), " --mail"),
    };
    match stands {
        Stands::Lost => {}
        Stands::Stuck(s) => writeln!(out, "{}", s.said(project))?,
        Stands::Here(Some(m)) => writeln!(
            out,
            "Project {project}: passed over, its {disk} is back already, from a copy taken {}, {} ago.",
            utc(m.taken_unix),
            age(now.saturating_sub(m.taken_unix))
        )?,
        Stands::Here(None) => writeln!(
            out,
            "Project {project}: passed over, it has a {disk} here. To put a copy in its place: \
             --project {project}{flag} --newest --replace."
        )?,
        Stands::NoCopy(why) => writeln!(
            out,
            "Project {project}: no {disk} here and none to put back: {why}."
        )?,
    }
    Ok(())
}

pub(super) fn list(
    out: &mut dyn Write,
    control: &Store,
    data: &Path,
    project: &str,
    kind: Kind,
    now: u64,
) -> Result<()> {
    let disk = kind.disk();
    registered(control, project)?;
    let found = choose::copies(control, project, kind)?;
    if found.is_empty() {
        writeln!(
            out,
            "No copies of a {disk} of project {project} in the catalogue. {ONLY_KNOWN}"
        )?;
    }
    for f in &found {
        let c = &f.copy;
        let whose = match f.whose {
            choose::Whose::Current => "of its disk",
            choose::Whose::Off => "of its disk, from before its backups were turned off",
            choose::Whose::Former => "of a deleted project of this name: always refused",
            choose::Whose::FormerMail => "of mailboxes that were deleted: always refused",
        };
        writeln!(
            out,
            "{}  taken {}, {} ago  {} bytes, {}, {whose}",
            c.record.name.escape_debug(),
            utc(c.taken_unix),
            age(now.saturating_sub(c.taken_unix)),
            c.main.as_ref().map_or(0, |m| m.data_size),
            f.unfit(now).unwrap_or_else(|| checked(c)),
        )?;
    }
    let back = choose::back(control, data, project, kind)?;
    match (choose::here(data, project, kind)?, back) {
        (Here::Nothing, _) => writeln!(out, "It has no {disk} here.")?,
        (_, Some(m)) => writeln!(
            out,
            "Its disk here was put back {} from {}.",
            utc(m.restored_unix),
            m.record.escape_debug()
        )?,
        _ => writeln!(
            out,
            "It has a {disk} here: --replace puts a copy in its place."
        )?,
    }
    say_kept(out, control, data, project, kind)
}

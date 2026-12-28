//! The `restore-disk` command line. As for `restore-db`: no key is ever an argument or printed, the
//! report goes to standard output, errors to standard error. It asks before it replaces a disk.

use super::super::now_unix;
use super::super::restore::by_hand::{Opened, ended, say_passed_over};
use super::super::restore::cli::{
    Console, ONLY_KNOWN, age, clean, on_process, open_control, parsed, typed, utc,
};
use super::super::restore::install::check_owner;
use super::super::restore::interrupt::{self, Interrupt};
use super::super::restore::pick::{Picked, checked, registered};
use super::choose::{self, Kind, Newest, Stands};
use super::mail;
use super::owner::{self, Whose};
use super::place::{Here, Placed, Placer, Places, clear, not_placed};
use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use jkbase_control::store::Store;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Put apps' data disks, or with --mail their mail disks, back from their off-host copies. Stop jkbase-server first, and run this
/// after restore-control and before restore-db. A disk that is here is left alone, unless
/// --replace is given.
/// Without --newest, --record or --all, the copies are listed. See docs/restore-control.md.
#[derive(Parser)]
#[command(name = "jkbase-server restore-disk")]
struct Args {
    #[arg(long, default_value = "/var/jkbase")]
    data_dir: PathBuf,

    /// The server's --backup-config file.
    #[arg(long, env = "JKBASE_BACKUP_CONFIG")]
    backup_config: PathBuf,

    /// The server's --domain.
    #[arg(long, default_value = "jkbase.app")]
    domain: String,

    /// The disk of the project's mail server instead of its app's: also with --all, and for the lists.
    #[arg(long)]
    mail: bool,

    /// Without it, the projects whose disk is lost are listed.
    #[arg(long)]
    project: Option<String>,

    /// Put back the newest copy of the project's disk that nothing is known against.
    #[arg(long, requires = "project", conflicts_with = "record")]
    newest: bool,

    /// Put back this copy, by its record's name in the list.
    #[arg(long, requires = "project")]
    record: Option<String>,

    /// Put back the newest such copy for every project that has copies and no disk here.
    #[arg(long, conflicts_with_all = ["project", "newest", "record"])]
    all: bool,

    /// Take the copy named by --record though it, or its file, was found bad.
    // Clap waives what is required if it conflicts with something given: so both.
    #[arg(long, requires = "record", conflicts_with_all = ["newest", "all"])]
    accept_bad: bool,

    /// Put the copy in the place of the disk the project has here, which is kept.
    #[arg(long, requires = "project", conflicts_with = "all")]
    replace: bool,

    /// Don't ask before replacing a disk. Needed where there is no terminal to ask on.
    #[arg(long, requires = "replace", conflicts_with = "all")]
    yes: bool,

    /// Open the copy with the recovery key in this file ("-": standard input) instead of the
    /// host key.
    #[arg(long)]
    recovery_key_file: Option<PathBuf>,
}

impl Args {
    fn kind(&self) -> Kind {
        match self.mail {
            true => Kind::Mail,
            false => Kind::App,
        }
    }
}

/// The command, from the process's arguments to its exit code.
pub(crate) async fn run() -> i32 {
    let stop = Arc::new(Interrupt::default());
    on_process(async |argv, c| {
        if let Err(e) = interrupt::watch(stop.clone()) {
            // Nowhere left to say that this failed.
            let _ = writeln!(c.err, "Error: listening for signals: {e}");
            return 1;
        }
        run_with(argv, c, &stop).await
    })
    .await
}

pub(super) async fn run_with(
    argv: impl Iterator<Item = OsString>,
    c: &mut Console<'_>,
    stop: &Interrupt,
) -> i32 {
    parsed(argv, c, async |args: &Args, c| command(args, c, stop).await).await
}

async fn command(args: &Args, c: &mut Console<'_>, stop: &Interrupt) -> Result<()> {
    let chosen = args.newest || args.record.is_some();
    ensure!(
        chosen || !args.replace,
        "--replace needs --newest or --record: which copy is to take the disk's place"
    );
    let control = open_control(&args.data_dir)?;
    check_owner(&args.data_dir)?;
    // Before anything else: a run that was cut off may have left a tenant's disk.
    clear(&args.data_dir)?;
    let now = now_unix();
    if args.all {
        return all(args, c, stop, &control, now).await;
    }
    let Some(project) = args.project.as_deref() else {
        return lost(c.out, &control, &args.data_dir, args.kind(), now);
    };
    if !chosen {
        return list(c.out, &control, &args.data_dir, project, args.kind(), now);
    }
    let before = nothing_yet(args, &control, project);
    stop.idle(before.clone());
    let (newest, with) = match ready(args, project, &control, now, c) {
        Ok(d) => d,
        Err(e) => return Err(ended(c, &before, e)),
    };
    let placer = placer(args, &with, &control, stop, now);
    let (placed, done) = one(c, &placer, &newest, args.replace).await;
    if placed {
        next(c.out, args.kind(), &[project.to_string()])?;
    }
    done
}

/// How things stand before anything was done.
fn nothing_yet(args: &Args, control: &Store, project: &str) -> String {
    match args.kind() {
        Kind::App => not_placed(project, false),
        Kind::Mail => mail::not_yet(control, &args.data_dir, project),
    }
}

/// The copy asked for and what opens it, once the operator agreed to what goes for it.
fn ready(
    args: &Args,
    project: &str,
    control: &Store,
    now: u64,
    c: &mut Console<'_>,
) -> Result<(Newest, Opened)> {
    let newest = match &args.record {
        Some(record) => choose::by_record(control, project, args.kind(), record, args.accept_bad)?,
        None => choose::newest(control, project, args.kind(), now)?,
    };
    // Before the question: the recovery key may come from where the answer does.
    let with = open(args, c)?;
    let here = choose::here(&args.data_dir, project, args.kind())?;
    if args.replace && !args.yes && here == Here::Disk {
        let taken = newest.picked.copy.taken_unix;
        writeln!(
            c.err,
            "Project {project} has a {} here. A copy taken {}, {} ago, takes its place: what {} since \
             is then only on the disk that is here now, which is kept.",
            args.kind().disk(),
            utc(taken),
            age(now.saturating_sub(taken)),
            match args.kind() {
                Kind::App => "the app wrote",
                Kind::Mail => "came or was written",
            }
        )?;
        ensure!(
            typed(c, "the project's id", project)?,
            "that is not the project's id"
        );
    }
    Ok((newest, with))
}

fn open(args: &Args, c: &mut Console<'_>) -> Result<Opened> {
    let key = args.recovery_key_file.as_deref();
    Opened::new(&args.backup_config, &args.domain, key, c)
}

/// Places on this machine what `with` opens.
fn placer<'a>(
    args: &'a Args,
    with: &'a Opened,
    control: &'a Store,
    interrupt: &'a Interrupt,
    now: u64,
) -> Placer<'a> {
    #[cfg(not(test))]
    let (disk, loops) = (&super::super::restore::room::Free::at, &loops_on);
    #[cfg(test)]
    let (disk, loops) = (&super::tests::free, &super::tests::loops_on);
    Placer {
        kind: args.kind(),
        control,
        data: &args.data_dir,
        // Disks go to no other bucket.
        s3: &with.setup.nightly,
        opener: &with.opener,
        interrupt,
        now,
        disk,
        loops,
        #[cfg(test)]
        after: &super::tests::after,
    }
}

#[cfg(not(test))]
fn loops_on(image: &Path) -> Result<Vec<String>> {
    Ok(jkbase_substrate::loops_using(image)?)
}

/// Place one and say so; returns whether it is in place, whatever failed after that.
async fn one(
    c: &mut Console<'_>,
    placer: &Placer<'_>,
    newest: &Newest,
    replace: bool,
) -> (bool, Result<()>) {
    match placer.place(&newest.picked, replace).await {
        Ok(p) => (true, report(c.out, placer, newest, &p)),
        Err(f) => (f.placed, Err(ended(c, &f.ending, f.cause))),
    }
}

/// Every project that lost its disk, whatever becomes of the others.
async fn all(
    args: &Args,
    c: &mut Console<'_>,
    stop: &Interrupt,
    control: &Store,
    now: u64,
) -> Result<()> {
    let standings = choose::standings(control, &args.data_dir, args.kind())?;
    let mut chosen = Vec::new();
    for (project, stands) in &standings {
        match stands {
            Stands::Lost => {
                chosen.push((project, choose::newest(control, project, args.kind(), now)))
            }
            Stands::Here(_) | Stands::CutShort | Stands::NoCopy(_) => {
                say(c.out, project, stands, args.kind(), now)?
            }
        }
    }
    if chosen.is_empty() {
        writeln!(
            c.out,
            "No project without a disk is known to have a copy of one. {ONLY_KNOWN}"
        )?;
        return Ok(());
    }
    let with = open(args, c)?;
    let placer = placer(args, &with, control, stop, now);
    let fit: Vec<&Picked> = (chosen.iter())
        .filter_map(|(_, n)| Some(&n.as_ref().ok()?.picked))
        .collect();
    placer.ensure_room(&fit).with_context(|| {
        format!(
            "there is no room for all {} disks at their full size. No disk was placed; put back the \
             most needed one by one, with --project",
            fit.len()
        )
    })?;
    let total = chosen.len();
    let (mut placed, mut failed, mut untidy) = (Vec::new(), Vec::new(), Vec::new());
    let mut tried = 0;
    for (project, newest) in chosen {
        tried += 1;
        let before = nothing_yet(args, control, project);
        stop.idle(before.clone());
        let (is_placed, done) = match newest {
            Ok(newest) => one(c, &placer, &newest, false).await,
            Err(e) => (false, Err(ended(c, &before, e))),
        };
        if let Err(e) = done {
            // Nowhere left to say that this failed.
            let _ = writeln!(
                c.err,
                "Project {project} failed: {}",
                clean(&format!("{e:#}"))
            );
            match is_placed {
                true => untidy.push(project.as_str()),
                false => failed.push(project.as_str()),
            }
        }
        if is_placed {
            placed.push(project.clone());
            // A signal may end the run while the next is fetched.
            let mut so_far = Vec::new();
            next(&mut so_far, args.kind(), &placed)?;
            stop.also(String::from_utf8(so_far)?);
        }
        if stop.asked() {
            break;
        }
    }
    if !placed.is_empty() {
        next(c.out, args.kind(), &placed)?;
    }
    let mut ended = Vec::new();
    // Told to stop during the last one, it did all there was to do.
    if tried < total {
        ended.push(format!(
            "stopped as told, after {tried} of {total} projects: run this again for the rest"
        ));
    }
    if !failed.is_empty() {
        ended.push(format!(
            "no disk was placed for {} of {tried} projects: {}. Why is said above; run this again \
             once that is put right, or for one at a time with --project",
            failed.len(),
            failed.join(", ")
        ));
    }
    if !untidy.is_empty() {
        ended.push(format!(
            "placed, but not all went well for {}: see above",
            untidy.join(", ")
        ));
    }
    if !ended.is_empty() {
        bail!(ended.join("\n"));
    }
    Ok(())
}

fn report(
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
    let (kept, end) = match kind {
        Kind::App => (p.kept()?, "the project's end"),
        Kind::Mail => (
            mail::kept(&p.own, None)?,
            "the end of the project or its mailboxes",
        ),
    };
    for k in kept {
        writeln!(
            out,
            "  A disk it had before is kept: {}. Nothing deletes it but {end}: do so \
             yourself once nobody needs it.",
            k.display()
        )?;
    }
    Ok(())
}

/// What to do once the disks of `placed` are in place.
fn next(out: &mut dyn Write, kind: Kind, placed: &[String]) -> Result<()> {
    if kind == Kind::Mail {
        writeln!(
            out,
            "\nIn place: {}.\n\
             Their mailboxes are on hold: mail that arrives waits, and nobody can read or send any \
             until the server has made the disk fit to serve.",
            placed.join(", ")
        )?;
        return Ok(());
    }
    writeln!(
        out,
        "\nIn place: {}.\n\
         An app starts anew from its disk, which is as if the power had failed when the copy was \
         taken. On a machine restore-control was run on, it does once it has been deployed again. \
         Managed databases that aren't on it: jkbase-server restore-db, next.",
        placed.join(", ")
    )?;
    Ok(())
}

/// One project's line, for one whose disk this command would not put back unasked.
fn say(out: &mut dyn Write, project: &str, stands: &Stands, kind: Kind, now: u64) -> Result<()> {
    let (disk, flag) = match kind {
        Kind::App => (kind.disk(), ""),
        Kind::Mail => (kind.disk(), " --mail"),
    };
    match stands {
        Stands::Lost => {}
        Stands::CutShort => writeln!(
            out,
            "Project {project}: passed over, putting its {disk} back was CUT SHORT, and its mail server \
             doesn't start. Finish it: --project {project}{flag} --newest --replace."
        )?,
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

fn lost(out: &mut dyn Write, control: &Store, data: &Path, kind: Kind, now: u64) -> Result<()> {
    let disk = kind.disk();
    let standings = choose::standings(control, data, kind)?;
    let mut n = 0;
    for (project, stands) in &standings {
        if !matches!(stands, Stands::Lost) {
            say(out, project, stands, kind, now)?;
            continue;
        }
        n += 1;
        match choose::newest(control, project, kind, now) {
            Ok(newest) => {
                let c = &newest.picked.copy;
                writeln!(
                    out,
                    "Project {project}: LOST its {disk}; a copy was taken {}, {} ago, {} bytes, {}.",
                    utc(c.taken_unix),
                    age(now.saturating_sub(c.taken_unix)),
                    c.main.as_ref().map_or(0, |m| m.data_size),
                    checked(c)
                )?;
            }
            Err(e) => writeln!(out, "Project {project}: LOST its {disk}; {e:#}.")?,
        }
    }
    if n == 0 {
        writeln!(
            out,
            "No project without a disk is known to have a copy of one. {ONLY_KNOWN}"
        )?;
    } else {
        writeln!(
            out,
            "{n} lost a disk there are copies of. Put back the newest copy of each with --all, or \
             list one's copies with --project."
        )?;
    }
    Ok(())
}

fn list(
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

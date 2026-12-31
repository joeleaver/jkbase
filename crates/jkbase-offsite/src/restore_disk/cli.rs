//! The `restore-disk` command line. As for `restore-db`: no key is ever an argument or printed, the
//! report goes to standard output, errors to standard error. It asks before it replaces a disk.

use super::super::now_unix;
use super::super::restore::by_hand::{Opened, ended};
use super::super::restore::cli::{
    Console, age, clean, on_process, open_control, parsed, typed, utc,
};
use super::super::restore::install::check_server_user;
use super::super::restore::interrupt::{self, Interrupt};
use super::super::restore::pick::{Picked, checked};
use super::choose::{self, Kind, Newest, Stands};
use super::free::{Holders, HoldersOf};
use super::place::{Here, Placer, clear, not_placed};
use super::say::{list, next, none_lost, report, say};
use super::{mail, mail_left};
use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use jkbase_control::store::Store;
use jkbase_layer_plan::SourceOffer;
#[cfg(not(test))]
use jkbase_mail_disk::FileIs;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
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

    /// The server's --mail-source-template. With --mail --replace it is asked whether the mail server could
    /// start on the copy.
    #[arg(long, env = "JKBASE_MAIL_SOURCE_TEMPLATE")]
    mail_source_template: Option<String>,

    /// The server's --mail-unpublished-source, for the same.
    #[arg(long, env = "JKBASE_MAIL_UNPUBLISHED_SOURCE")]
    mail_unpublished_source: Option<String>,

    /// The server's --mail-source-on-request, for the same.
    #[arg(long, env = "JKBASE_MAIL_SOURCE_ON_REQUEST")]
    mail_source_on_request: Option<String>,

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

    /// Put the copy in the place of the disk the project has here, which is kept. The VM that still runs
    /// on that disk, if any, is stopped, and no other.
    #[arg(long, requires = "project", conflicts_with = "all")]
    replace: bool,

    /// With --mail: a run was cut short, and its mail server doesn't start. Give that restore up, and let the
    /// disk from before serve on, which never got the copy. Refused if that disk isn't fit to.
    #[arg(long, requires = "mail", requires = "project",
        conflicts_with_all = ["newest", "record", "all", "replace"])]
    give_up: bool,

    /// Don't ask before replacing a disk and stopping its VM. Needed where there is no terminal to ask on.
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
pub async fn run(holders_of: HoldersOf) -> i32 {
    let stop = Arc::new(Interrupt::default());
    on_process(async |argv, c| {
        if let Err(e) = interrupt::watch(stop.clone()) {
            // Nowhere left to say that this failed.
            let _ = writeln!(c.err, "Error: listening for signals: {e}");
            return 1;
        }
        run_with(argv, c, &stop, holders_of).await
    })
    .await
}

pub(super) async fn run_with(
    argv: impl Iterator<Item = OsString>,
    c: &mut Console<'_>,
    stop: &Interrupt,
    holders_of: HoldersOf,
) -> i32 {
    parsed(argv, c, async |args: &Args, c| {
        command(args, c, stop, holders_of).await
    })
    .await
}

async fn command(
    args: &Args,
    c: &mut Console<'_>,
    stop: &Interrupt,
    holders_of: HoldersOf,
) -> Result<()> {
    let chosen = args.newest || args.record.is_some();
    ensure!(
        chosen || !args.replace,
        "--replace needs --newest or --record: which copy is to take the disk's place"
    );
    check_server_user(&args.data_dir)?;
    let control = open_control(&args.data_dir)?;
    // Before anything else: a run that was cut off may have left a tenant's disk.
    clear(&args.data_dir)?;
    let mut told = false;
    let done = with_disks(
        args,
        c,
        stop,
        &control,
        &*holders_of(&args.data_dir),
        &mut told,
    )
    .await;
    if told && args.kind() == Kind::App {
        mail_left::say(c.out, &control, &args.data_dir);
    }
    done
}

/// Whatever the command is to do. `told`: it came as far as to say what became of the disks.
async fn with_disks(
    args: &Args,
    c: &mut Console<'_>,
    stop: &Interrupt,
    control: &Store,
    holders: &dyn Holders,
    told: &mut bool,
) -> Result<()> {
    let now = now_unix();
    if args.all {
        return all(args, c, stop, control, holders, now, told).await;
    }
    let Some(project) = args.project.as_deref() else {
        *told = true;
        return lost(c.out, control, args, now);
    };
    if args.give_up {
        mail::give_up(control, &args.data_dir, project, now)?;
        writeln!(
            c.out,
            "Project {project}: the restore that was cut short is given up. The mail disk from before is \
             its disk, unchanged, and its mail server starts with the server."
        )?;
        return Ok(());
    }
    if !(args.newest || args.record.is_some()) {
        return list(c.out, control, &args.data_dir, project, args.kind(), now);
    }
    let before = nothing_yet(args, control, project);
    stop.idle(before.clone());
    let (newest, with) = match ready(args, project, control, now, c) {
        Ok(d) => d,
        Err(e) => return Err(ended(c, &before, e)),
    };
    let placer = placer(args, &with, control, holders, stop, now);
    let (placed, done) = one(c, &placer, &newest, args.replace).await;
    if !placed {
        return done;
    }
    *told = true;
    let (know, known) = after(args, control, project);
    c.out
        .write_all(next(args.kind(), &[project], &know).as_bytes())?;
    done?;
    ensure!(
        known,
        "the disk is in place, but not all is known of {project}: see above"
    );
    Ok(())
}

/// How things stand before anything was done.
fn nothing_yet(args: &Args, control: &Store, project: &str) -> String {
    match args.kind() {
        Kind::App => not_placed(project, false),
        Kind::Mail => mail::not_yet(control, &args.data_dir, project, false),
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
             is then only on the disk that is here now, which is kept. {} is stopped for this if it still \
             runs, and no other project's.",
            args.kind().disk(),
            utc(taken),
            age(now.saturating_sub(taken)),
            match args.kind() {
                Kind::App => "the app wrote",
                Kind::Mail => "came or was written",
            },
            match args.kind() {
                Kind::App => "The app's VM",
                Kind::Mail => "The mail server's VM",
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
    holders: &'a dyn Holders,
    interrupt: &'a Interrupt,
    now: u64,
) -> Placer<'a> {
    #[cfg(not(test))]
    let (disk, loops, born) = (
        &super::super::restore::room::Free::at,
        &loops_on,
        &FileIs::of,
    );
    #[cfg(test)]
    let (disk, loops, born) = (
        &super::tests::free,
        &super::tests::loops_on,
        &super::tests::born,
    );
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
        holders,
        source: SourceOffer {
            published: args.mail_source_template.clone(),
            unpublished: args.mail_unpublished_source.clone(),
            on_request: args.mail_source_on_request.clone(),
        },
        born,
        #[cfg(test)]
        after: &super::tests::after,
    }
}

#[cfg(not(test))]
fn loops_on(image: &std::path::Path) -> Result<Vec<String>> {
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

/// What to know of `project` now that its disk is in place, if anything, and whether that is known.
fn after(args: &Args, control: &Store, project: &str) -> (Vec<String>, bool) {
    match args.kind() {
        Kind::App => (Vec::new(), true),
        Kind::Mail => match mail::after(control, project) {
            Ok(said) => (vec![said], true),
            Err(said) => (vec![said], false),
        },
    }
}

/// Every project that lost its disk, whatever becomes of the others.
async fn all(
    args: &Args,
    c: &mut Console<'_>,
    stop: &Interrupt,
    control: &Store,
    holders: &dyn Holders,
    now: u64,
    told: &mut bool,
) -> Result<()> {
    let standings = choose::standings(control, &args.data_dir, args.kind())?;
    let (mut chosen, mut stuck, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
    for (project, stands) in &standings {
        match stands {
            Ok(Stands::Lost) => {
                chosen.push((project, choose::newest(control, project, args.kind(), now)))
            }
            Ok(stands) => {
                if matches!(stands, Stands::Stuck(_)) {
                    stuck.push(project.as_str());
                }
                say(c.out, project, stands, args.kind(), now)?
            }
            Err(e) => {
                writeln!(c.out, "{}", cant_tell(project, args.kind(), e))?;
                unknown.push(project.as_str());
            }
        }
    }
    let mut wrong = Vec::new();
    if !stuck.is_empty() {
        wrong.push(format!(
            "passed over, as putting their mail disks back was cut short, or a file beside them is damaged, \
             and that needs a choice: {}. The ways out are said above",
            stuck.join(", ")
        ));
    }
    if !unknown.is_empty() {
        wrong.push(not_found_out(&unknown));
    }
    if chosen.is_empty() {
        *told = true;
        ensure!(wrong.is_empty(), wrong.join("\n"));
        return none_lost(c.out, args.kind());
    }
    let with = open(args, c)?;
    let placer = placer(args, &with, control, holders, stop, now);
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
    let mut to_know = Vec::new();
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
            placed.push(project.as_str());
            let (know, known) = after(args, control, project);
            to_know.extend(know);
            if !known && !untidy.contains(&project.as_str()) {
                untidy.push(project);
            }
            // A signal may end the run while the next is fetched.
            stop.also(next(args.kind(), &placed, &to_know));
        }
        if stop.asked() {
            break;
        }
    }
    *told = true;
    if !placed.is_empty() {
        c.out
            .write_all(next(args.kind(), &placed, &to_know).as_bytes())?;
    }
    // Told to stop during the last one, it did all there was to do.
    if tried < total {
        wrong.push(format!(
            "stopped as told, after {tried} of {total} projects: run this again for the rest"
        ));
    }
    if !failed.is_empty() {
        wrong.push(format!(
            "no disk was placed for {} of {tried} projects: {}. Why is said above; run this again \
             once that is put right, or for one at a time with --project",
            failed.len(),
            failed.join(", ")
        ));
    }
    if !untidy.is_empty() {
        wrong.push(format!(
            "placed, but not all went well for {}: see above",
            untidy.join(", ")
        ));
    }
    if !wrong.is_empty() {
        bail!(wrong.join("\n"));
    }
    Ok(())
}

/// The line of a project whose disk may be there or not.
fn cant_tell(project: &str, kind: Kind, why: &anyhow::Error) -> String {
    let why = clean(&format!("{why:#}"));
    format!(
        "Project {project}: how its {} stands couldn't be found out: {why}.",
        kind.disk()
    )
}

fn not_found_out(of: &[&str]) -> String {
    format!(
        "passed over, as it couldn't be found out whether their disks are here: {}. Why is said above",
        of.join(", ")
    )
}

fn lost(out: &mut dyn Write, control: &Store, args: &Args, now: u64) -> Result<()> {
    let (data, kind) = (args.data_dir.as_path(), args.kind());
    let disk = kind.disk();
    let standings = choose::standings(control, data, kind)?;
    let flag = if kind == Kind::Mail { "--mail " } else { "" };
    let (mut n, mut stuck, mut unknown) = (0, false, Vec::new());
    for (project, stands) in &standings {
        let stands = match stands {
            Ok(s) => s,
            Err(e) => {
                writeln!(out, "{}", cant_tell(project, kind, e))?;
                unknown.push(project.as_str());
                continue;
            }
        };
        if !matches!(stands, Stands::Lost) {
            stuck |= matches!(stands, Stands::Stuck(_));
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
    if n > 0 {
        writeln!(
            out,
            "{n} lost a disk there are copies of. Put back the newest copy of each with {flag}--all, or \
             list one's copies with {flag}--project."
        )?;
    } else if !stuck && unknown.is_empty() {
        none_lost(out, kind)?;
    }
    ensure!(unknown.is_empty(), not_found_out(&unknown));
    Ok(())
}

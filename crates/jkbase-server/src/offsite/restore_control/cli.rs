//! The `restore-control` command line. As for `restore-files`: no key is ever an argument or
//! printed, the report goes to standard output, the question and errors to standard error.

use super::super::restore::cli::{Console, age, on_process, parsed, recovery_key, typed, utc};
use super::super::restore::interrupt::{self, Interrupt};
use super::super::restore::room::Free;
use super::super::{config, now_unix};
use super::copies::{self, ControlCopy};
use super::ending::{Ending, Failed, Live, UNTOUCHED};
use super::machine::run_on;
use super::{Report, Request, restore};
use anyhow::{Result, ensure};
use clap::Parser;
use jkbase_control::store::{CopySchedule, SnapshotFacts};
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Restore the server's control store on a new machine, from an off-host copy and the recovery
/// key. Without --newest or --version, the copies are listed. See docs/restore-control.md.
#[derive(Parser)]
#[command(name = "jkbase-server restore-control")]
struct Args {
    #[arg(long, default_value = "/var/jkbase")]
    data_dir: PathBuf,

    /// The server's --backup-config file.
    #[arg(long, env = "JKBASE_BACKUP_CONFIG")]
    backup_config: PathBuf,

    /// The server's --domain.
    #[arg(long, default_value = "jkbase.app")]
    domain: String,

    /// Restore the copy uploaded last.
    #[arg(long, requires = "recovery_key_file", conflicts_with = "version")]
    newest: bool,

    /// Restore this copy, by the version id in the list.
    #[arg(long, requires = "recovery_key_file")]
    version: Option<String>,

    /// The file with the recovery key ("-": standard input).
    #[arg(long)]
    recovery_key_file: Option<PathBuf>,

    /// Leave the hourly bucket out, say because it can't be reached.
    #[arg(long)]
    nightly_only: bool,

    /// Replace the control store that is there, keeping it beside the new one.
    #[arg(long)]
    replace: bool,

    /// Move every project's files that are on this disk out of the way, to a directory beside
    /// them, instead of asking the control store there which are the same projects as the copy's.
    #[arg(long)]
    set_all_aside: bool,

    /// Take a copy that doesn't say when it was taken, or says another day than its upload.
    #[arg(long)]
    accept_age: bool,

    /// Don't ask before going on. Needed where there is no terminal to ask on.
    #[arg(long)]
    yes: bool,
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

pub(in crate::offsite) async fn run_with(
    argv: impl Iterator<Item = OsString>,
    c: &mut Console<'_>,
    stop: &Interrupt,
) -> i32 {
    parsed(argv, c, async |args: &Args, c| command(args, c, stop).await).await
}

async fn command(args: &Args, c: &mut Console<'_>, stop: &Interrupt) -> Result<()> {
    let key_file = args.recovery_key_file.as_deref();
    let Some(key_file) = key_file.filter(|_| args.newest || args.version.is_some()) else {
        let setup = config::load_for_restore(&args.backup_config, &args.domain, c.allow_http)?;
        let hourly = setup.hourly.as_ref().filter(|_| !args.nightly_only);
        let found = copies::list(&setup.nightly, hourly).await?;
        return list(c.out, &found, now_unix());
    };
    stop.idle(UNTOUCHED.into());
    restoring(args, key_file, c, stop).await.map_err(|e| {
        // Nowhere left to say that this failed.
        let _ = writeln!(c.err, "\n{}\n", e.ending);
        e.cause
    })
}

async fn restoring(
    args: &Args,
    key_file: &Path,
    c: &mut Console<'_>,
    stop: &Interrupt,
) -> Result<(), Failed> {
    let setup = config::load_for_restore(&args.backup_config, &args.domain, c.allow_http)?;
    let hourly = setup.hourly.as_ref().filter(|_| !args.nightly_only);
    let now = now_unix();
    let console = &mut *c;
    let later = Cell::new(0);
    let done = run_on(&args.data_dir, args.replace, stop, async |m| {
        let recovery = recovery_key(key_file, console.input)?;
        ensure!(
            recovery.to_public().to_string() == setup.recovery.to_string(),
            "that is not the private half of the backup config's recovery_recipient"
        );
        let found = copies::list(&setup.nightly, hourly).await?;
        let uploads: Vec<u64> = found.iter().map(|c| c.uploaded_unix).collect();
        let copy = copies::pick(found, args.version.as_deref())?;
        let newer = uploads.iter().filter(|at| **at > copy.uploaded_unix);
        later.set(newer.count());
        let s3 = match copy.schedule {
            CopySchedule::Hourly => hourly.unwrap_or(&setup.nightly),
            CopySchedule::Nightly => &setup.nightly,
        };
        let c = RefCell::new(console);
        let req = Request {
            s3,
            copy: &copy,
            host_key_file: &setup.host_key_file,
            set_all_aside: args.set_all_aside,
            accept_age: args.accept_age,
            now,
            confirm: &|facts, aside| confirm(&mut c.borrow_mut(), args, &copy, facts, aside, now),
            disk: &Free::at,
            #[cfg(test)]
            after: &|_| Ok(()),
        };
        restore(req, recovery, m).await
    })
    .await?;
    report(c.out, &done, later.get()).map_err(|e| Failed {
        cause: e.context("printing the report"),
        ending: Ending::look(&args.data_dir, Live::Restored, Vec::new()).to_string(),
    })
}

fn schedule(c: &ControlCopy) -> &'static str {
    match c.schedule {
        CopySchedule::Nightly => "nightly",
        CopySchedule::Hourly => "hourly",
    }
}

fn list(out: &mut dyn Write, copies: &[ControlCopy], now: u64) -> Result<()> {
    if copies.is_empty() {
        writeln!(out, "There are no copies of the control store.")?;
    }
    for c in copies {
        writeln!(
            out,
            "{:?}  uploaded {}, {} ago  {}, {} bytes",
            c.version_id,
            utc(c.uploaded_unix),
            age(now.saturating_sub(c.uploaded_unix)),
            schedule(c),
            c.size
        )?;
    }
    Ok(())
}

/// Say what the copy is and what isn't known of it, and have the operator agree.
fn confirm(
    c: &mut Console<'_>,
    args: &Args,
    copy: &ControlCopy,
    facts: &SnapshotFacts,
    aside: &[String],
    now: u64,
) -> Result<()> {
    let taken = facts
        .taken_unix
        .map_or_else(|| "it doesn't say when".to_string(), utc);
    writeln!(
        c.err,
        "This {} copy was uploaded {}, {} ago. By its own account it was taken: {taken}.\n\
         It has {} projects of {} owners, and {} data keys.\n\
         It opens with the recovery key and is whole. That does not prove this server made it, \
         and neither do these numbers: somebody who changed one of its copies would keep them. \
         A copy uploaded after the server was lost is not its own.\n\
         Everything changed after it was taken is lost: keys and tokens revoked since work again.",
        schedule(copy),
        utc(copy.uploaded_unix),
        age(now.saturating_sub(copy.uploaded_unix)),
        facts.projects,
        facts.tenants,
        facts.data_keys,
    )?;
    if facts.unknown_to_maker > 0 {
        writeln!(
            c.err,
            "An older server than the store's newest made it: it copied {} tables whole without \
             knowing what is in them. This one knows them.",
            facts.unknown_to_maker
        )?;
    }
    if args.replace {
        writeln!(
            c.err,
            "It replaces the control store there is, if any, which is kept."
        )?;
    }
    if !aside.is_empty() {
        writeln!(
            c.err,
            "On this disk are files of {} projects that are not the copy's, or not known to be. \
             They are moved out of the way, and stay on this disk. But what only they name in the \
             slow tier is deleted there once the hold is lifted (docs/restore-control.md, step 7), \
             unless they are put back first:",
            aside.len()
        )?;
        for id in aside {
            writeln!(c.err, "  {id}")?;
        }
    }
    if args.yes {
        return Ok(());
    }
    ensure!(typed(c, "the word restore", "restore")?, "not confirmed");
    Ok(())
}

/// `later`: how many copies of the control store were uploaded after the one restored.
fn report(out: &mut dyn Write, r: &Report, later: usize) -> Result<()> {
    writeln!(
        out,
        "Restored the control store: {} projects, {} data keys, each checked under this \
         machine's host key{}.",
        r.facts.projects,
        r.moved.data_keys,
        if r.host_key_made {
            ", which was made now"
        } else {
            ""
        }
    )?;
    if let Some(p) = &r.replaced {
        writeln!(out, "The one that was here is kept: {}", p.display())?;
    }
    let earlier: Vec<_> = (r.kept.iter())
        .filter(|p| Some(*p) != r.replaced.as_ref())
        .collect();
    if !earlier.is_empty() {
        writeln!(
            out,
            "Kept by earlier runs. If one was cut off, the server's own is among these:"
        )?;
        for p in earlier {
            writeln!(out, "  {}", p.display())?;
        }
    }
    if !r.set_aside.is_empty() {
        writeln!(
            out,
            "Files of other projects, set aside now or before, are in:"
        )?;
        for dir in &r.set_aside {
            writeln!(out, "  {}", dir.display())?;
        }
        writeln!(
            out,
            "Nothing deletes them. But what only they name in the slow tier is deleted there once \
             the hold is lifted (docs/restore-control.md, step 7), unless they are put back first. \
             A kept control store may have the only keys to it: keep each as long as them."
        )?;
    }
    let by_record = "have copies of their app's disk that restore-disk takes only with --record, as \
        their backups were turned off or none is known to be sound";
    let mut lists = vec![(
        "have a copy of their app's disk, for restore-disk",
        &r.disks,
    )];
    if !r.disks_by_record.is_empty() {
        lists.push((by_record, &r.disks_by_record));
    }
    lists.extend([
        ("lost a database that restore-db brings back", &r.databases),
        ("have copies of their files, for restore-files", &r.files),
        ("must be deployed again", &r.moved.to_redeploy),
    ]);
    for (what, ids) in lists {
        writeln!(out, "{} projects {what}:", ids.len())?;
        for id in ids {
            writeln!(out, "  {id}")?;
        }
    }
    // The bucket can't fill the gap: its files are named by random ids, not by project.
    writeln!(
        out,
        "That is what this control store knew when it was taken{}. Copies of disks, databases and files \
         made later, and projects made later, are not in these lists: a project that is missing \
         may have copies all the same.",
        (r.facts.taken_unix).map_or_else(String::new, |t| format!(", {}", utc(t)))
    )?;
    if later > 0 {
        writeln!(
            out,
            "{later} copies of the control store were uploaded after this one, and know of more. \
             If the server made them (docs/restore-control.md, step 4), restore the newest \
             instead, now: run this again with --replace. Not if you chose this one because a newer \
             one was damaged or refused."
        )?;
    }
    // Which projects had a disk was known only from files on the lost machine.
    writeln!(
        out,
        "Run restore-disk before restore-db, which passes over a database that came back with its \
         app's disk. Files that a server app wrote to its own disk are lost for good if no copy of \
         the disk is known here: the app starts with an empty one, and restore-db brings back only a \
         database, also one that shared the disk. Which projects without a copy had such files is \
         not recorded: ask their owners."
    )?;
    writeln!(
        out,
        "Don't start the server yet: docs/restore-control.md says what comes next."
    )?;
    Ok(out.flush()?)
}

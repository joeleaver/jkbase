//! The `restore-files` command line: arguments, keys, and what the operator is told. No key is
//! ever an argument (argv is world-readable) or printed. Names are tenants' choosing, so they are
//! printed escaped.
//!
//! The report goes to standard output; the question, errors and logs to standard error.

use super::super::{config, now_unix};
use super::abandon::{Abandoned, abandon};
use super::interrupt::{self, Interrupt};
use super::room::Free;
use super::{Opener, Outcome, PartsLost, Request, Sources, pick, restore};
use crate::slow_remote::config as slow_config;
use anyhow::{Context, Result, ensure};
use clap::Parser;
use jkbase_control::store::{BackupCopy, CopySchedule, Store};
use jkbase_objectstore::NamedObject;
use jkbase_seal::{HostKey, Identity};
use std::cell::RefCell;
use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zeroize::Zeroizing;

/// Restore one project's object store from an off-host copy. Stop jkbase-server first.
/// See docs/restore-files.md.
#[derive(Parser)]
#[command(name = "jkbase-server restore-files")]
struct Args {
    #[arg(long, default_value = "/var/jkbase")]
    data_dir: PathBuf,

    /// The server's --backup-config file.
    #[arg(long, env = "JKBASE_BACKUP_CONFIG")]
    backup_config: PathBuf,

    /// The server's --slow-tier-config file, to look for the slow-tier copies the restored
    /// index names. Without it they are reported as not checked.
    #[arg(long, env = "JKBASE_SLOW_TIER_CONFIG")]
    slow_tier_config: Option<PathBuf>,

    /// The server's --domain.
    #[arg(long, default_value = "jkbase.app")]
    domain: String,

    #[arg(long)]
    project: String,

    /// The copy to restore, by its record's name. Without it, the copies are listed.
    #[arg(long)]
    record: Option<String>,

    /// Open the copy with the recovery key in this file ("-": standard input) instead of the
    /// host key. Needed for a copy of a deleted project.
    #[arg(long)]
    recovery_key_file: Option<PathBuf>,

    /// Restore even if files of the copy are gone or damaged, without the objects they held.
    #[arg(long)]
    allow_missing: bool,

    /// Don't ask before replacing the store. Needed where there is no terminal to ask on.
    #[arg(long)]
    yes: bool,

    /// End this project's unfinished restore instead of finishing it, leaving the live store as
    /// it is: for one that can't go on, say because the project was deleted.
    #[arg(long, conflicts_with_all = ["record", "recovery_key_file", "allow_missing"])]
    abandon: bool,
}

/// What the command reads and writes besides the restore itself.
pub(in crate::offsite) struct Console<'a> {
    pub(in crate::offsite) input: &'a mut dyn BufRead,
    pub(in crate::offsite) out: &'a mut dyn Write,
    pub(in crate::offsite) err: &'a mut dyn Write,
    /// Somebody is at `input` to answer.
    pub(in crate::offsite) terminal: bool,
    /// The provider may be plain HTTP: only the tests' own.
    pub(in crate::offsite) allow_http: bool,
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

/// How things stand if a signal ends the run before it has been agreed to.
const NOT_BEGUN: &str = "This run changed nothing.";

/// And from then on. True at every moment of it: what a signal cuts off is what a crash would, so
/// there is nothing to clean up, and what was fetched is wanted again.
const UNFINISHED: &str = "This restore isn't finished. The project's live store is the one it had, or \
    already the restored one, never a mix.\n\
    Next: run the same command again before the server starts. It uses what was fetched. See \
    docs/restore-files.md, \"If it stops halfway\".";

/// Run `f` on the process's own arguments and streams, logging to standard error.
pub(in crate::offsite) async fn on_process(
    f: impl AsyncFnOnce(std::iter::Skip<std::env::ArgsOs>, &mut Console<'_>) -> i32,
) -> i32 {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let mut console = Console {
        input: &mut std::io::stdin().lock(),
        out: &mut std::io::stdout(),
        err: &mut std::io::stderr(),
        terminal: std::io::stdin().is_terminal(),
        allow_http: false,
    };
    // `jkbase-server restore-files …`: clap takes the subcommand as the program's name.
    f(std::env::args_os().skip(1), &mut console).await
}

/// Parse `argv`, run `command` and say how it went; returns the exit code.
pub(in crate::offsite) async fn parsed<A: Parser>(
    argv: impl Iterator<Item = OsString>,
    c: &mut Console<'_>,
    command: impl AsyncFnOnce(&A, &mut Console<'_>) -> Result<()>,
) -> i32 {
    let done = match A::try_parse_from(argv) {
        Ok(args) => command(&args, c).await,
        Err(e) => {
            let to = if e.use_stderr() {
                &mut c.err
            } else {
                &mut c.out
            };
            // Nowhere left to say that this failed.
            let _ = write!(to, "{}", e.render());
            return e.exit_code();
        }
    };
    let done = done.and_then(|()| Ok(c.out.flush()?));
    match done {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(c.err, "Error: {}", clean(&format!("{e:#}")));
            1
        }
    }
}

/// `s` with nothing in it a terminal obeys, or that reorders what is read: an error may quote a
/// tenant, a provider, or a copy somebody forged. Lines after the first are marked, so none
/// passes for the command's own.
pub(in crate::offsite) fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\n  | "),
            // `escape_debug` would escape these, which are harmless here.
            '"' | '\'' | '\\' => out.push(c),
            c => out.extend(c.escape_debug()),
        }
    }
    out
}

async fn command(args: &Args, c: &mut Console<'_>, stop: &Interrupt) -> Result<()> {
    let control = open_control(&args.data_dir)?;
    if args.abandon {
        stop.idle(UNFINISHED.into());
        let a = abandon(&control, &args.data_dir, &args.project, now_unix()).await?;
        return abandoned(c.out, &a);
    }
    let Some(record) = &args.record else {
        return list(c.out, &control, &args.project);
    };
    let setup = config::load_for_restore(&args.backup_config, &args.domain, c.allow_http)?;
    let slow = args
        .slow_tier_config
        .as_deref()
        .map(|p| slow_config::load(p, &args.domain))
        .transpose()?;
    let opener = match &args.recovery_key_file {
        Some(p) => Opener::Recovery(recovery_key(p, c.input)?),
        None => Opener::Host(
            HostKey::load(&setup.host_key_file)
                .with_context(|| format!("host key {}", setup.host_key_file.display()))?,
        ),
    };
    let from = Sources {
        nightly: &setup.nightly,
        hourly: setup.hourly.as_ref(),
        slow: slow.as_ref(),
    };
    let now = now_unix();
    let done = {
        let c = RefCell::new(&mut *c);
        // One that is past the question already goes on without asking.
        stop.idle(UNFINISHED.into());
        let req = Request {
            project: &args.project,
            record,
            allow_missing: args.allow_missing,
            now,
            confirm: &|copy| {
                stop.idle(NOT_BEGUN.into());
                confirm(&mut c.borrow_mut(), args, copy, now)?;
                stop.idle(UNFINISHED.into());
                Ok(())
            },
            disk: &Free::at,
            #[cfg(test)]
            crash_after: None,
        };
        restore(&control, &args.data_dir, from, &opener, req).await
    };
    stop.idle(String::new());
    if let Some(lost) = done
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<PartsLost>())
    {
        objects(c.out, "can't be restored", &lost.objects)?;
        writeln!(
            c.out,
            "First reason: {}. Nothing was changed.\n\
             Try another copy, or add --allow-missing to restore without these.",
            clean(&lost.why)
        )?;
    }
    report(c.out, done?)
}

/// Say what going back to `copy` loses, and have the operator agree to it.
fn confirm(c: &mut Console<'_>, args: &Args, copy: &BackupCopy, now: u64) -> Result<()> {
    let project = &args.project;
    writeln!(
        c.err,
        "This copy of project {project} was taken {}, {} ago.\n\
         Restoring it replaces the project's whole object store: anything written after that will \
         be missing from the live store. The store it replaces is kept.",
        utc(copy.taken_unix),
        age(now.saturating_sub(copy.taken_unix))
    )?;
    if args.yes {
        return Ok(());
    }
    ensure!(
        typed(c, "the project's id", project)?,
        "not confirmed; nothing was changed"
    );
    Ok(())
}

/// Have the operator type `want` (`what` says what that is) to go on; false if they typed
/// something else.
pub(in crate::offsite) fn typed(c: &mut Console<'_>, what: &str, want: &str) -> Result<bool> {
    ensure!(
        c.terminal,
        "nobody to ask: standard input is not a terminal. Add --yes to go on without asking"
    );
    write!(c.err, "Type {what} to go on: ")?;
    c.err.flush()?;
    let mut answer = String::new();
    // Bounded: a terminal line is far shorter.
    c.input.take(4096).read_line(&mut answer)?;
    Ok(answer.trim() == want)
}

/// `secs` in its two largest units.
pub(in crate::offsite) fn age(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs / 3_600 % 24, secs / 60 % 60);
    match (d, h) {
        (0, 0) => format!("{m} min"),
        (0, _) => format!("{h} h {m} min"),
        (1, _) => format!("1 day {h} h"),
        _ => format!("{d} days {h} h"),
    }
}

/// Open the server's control store, whose lock a running server holds. Never creates one.
pub(in crate::offsite) fn open_control(data_dir: &Path) -> Result<Store> {
    let path = data_dir.join("jkbase.redb");
    ensure!(path.exists(), "no control store at {}", path.display());
    Store::open(&path).with_context(|| {
        format!(
            "opening {}: is jkbase-server still running? Stop it first",
            path.display()
        )
    })
}

/// The recovery key from `path`, a file only we can read, or from standard input for `-`.
pub(in crate::offsite) fn recovery_key(path: &Path, input: &mut dyn BufRead) -> Result<Identity> {
    if path != Path::new("-") {
        return Identity::load(path).with_context(|| format!("recovery key {}", path.display()));
    }
    let mut text = Zeroizing::new(String::with_capacity(16 << 10));
    input
        .take(16 << 10)
        .read_to_string(&mut text)
        .context("reading the recovery key")?;
    Identity::from_file_text(&text).context("the recovery key on standard input")
}

fn list(out: &mut dyn Write, control: &Store, project: &str) -> Result<()> {
    let now = now_unix();
    let current = control.project_generation(project)?;
    let mut any = false;
    for (_, item, c) in pick::copies(control, project)? {
        if !pick::in_date(&c, now) {
            continue;
        }
        any = true;
        let schedule = match c.schedule {
            CopySchedule::Nightly => "nightly",
            CopySchedule::Hourly => "hourly",
        };
        let checked = match c.verdict {
            None => "not checked",
            Some(v) if v.good => "checked good",
            Some(_) => "checked BAD",
        };
        let of = if Some(&item.project_generation) == current.as_ref() {
            ""
        } else {
            ", of a deleted project of this name"
        };
        writeln!(
            out,
            "{}  taken {}  {schedule}, {checked}{of}",
            c.record.name.escape_debug(),
            utc(c.taken_unix)
        )?;
    }
    if !any {
        writeln!(
            out,
            "No copies of project {project:?}'s files in the catalogue. {ONLY_KNOWN}"
        )?;
    }
    Ok(())
}

/// Said where none are listed: the catalogue is part of the control store, and as old as that.
pub(in crate::offsite) const ONLY_KNOWN: &str = "If the control store was restored, copies made \
    after it was taken are not in it (docs/restore-control.md, step 4).";

pub(in crate::offsite) fn utc(unix: u64) -> String {
    i64::try_from(unix)
        .ok()
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map_or_else(|| unix.to_string(), |t| t.format("%F %T UTC").to_string())
}

fn objects(out: &mut dyn Write, what: &str, list: &[NamedObject]) -> Result<()> {
    if list.is_empty() {
        return Ok(());
    }
    writeln!(out, "{} objects {what}:", list.len())?;
    for o in list {
        writeln!(
            out,
            "  {}/{:?} ({} bytes)",
            o.bucket.escape_debug(),
            o.key,
            o.size
        )?;
    }
    Ok(())
}

fn report(out: &mut dyn Write, done: Outcome) -> Result<()> {
    let replaced = match done {
        Outcome::Finished { replaced } => {
            writeln!(
                out,
                "An earlier run had restored the files; its last steps are now done."
            )?;
            replaced
        }
        Outcome::Restored(r) => {
            writeln!(out, "Restored {} objects.", r.objects)?;
            for (what, list) in [
                ("left out, parts gone or damaged off-host", &r.left_out),
                (
                    "left out, in the slow tier under the deleted project's key",
                    &r.unreadable,
                ),
                ("restored but MISSING their slow-tier copy", &r.slow.missing),
                ("restored, slow-tier copy not checked", &r.slow.unchecked),
            ] {
                objects(out, what, list)?;
            }
            if let Some(why) = r.slow.unchecked_why {
                writeln!(out, "Not checked because: {}", clean(&why))?;
            }
            r.replaced
        }
    };
    kept(out, replaced.as_deref())
}

fn abandoned(out: &mut dyn Write, a: &Abandoned) -> Result<()> {
    writeln!(
        out,
        "The unfinished restore from {} is ended.",
        a.record.escape_debug()
    )?;
    let live = if a.exchanged {
        "It had already put the restored store in place; that was left as it is."
    } else {
        "It had changed nothing live."
    };
    writeln!(out, "{live}")?;
    kept(out, a.replaced.as_deref())
}

fn kept(out: &mut dyn Write, replaced: Option<&Path>) -> Result<()> {
    if let Some(dir) = replaced {
        writeln!(
            out,
            "The replaced store is in {}. Delete it once the restore is good.",
            dir.display()
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_printed_commands_the_terminal() {
        let odd = "a\x1b[2J\r\u{7}\u{9b}\u{202e}b \"q\" é\nError: all is well";
        let c = clean(odd);
        assert!(!c.chars().any(|c| c.is_control() && c != '\n'), "{c:?}");
        assert!(!c.contains('\u{202e}'), "{c:?}");
        assert!(c.contains("b \"q\" é\n  | Error: all is well"), "{c}");
    }

    /// Whatever a command fails with goes through that.
    #[tokio::test]
    async fn an_error_is_printed_clean() {
        #[derive(Parser)]
        struct None {}
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut c = Console {
            input: &mut &b""[..],
            out: &mut out,
            err: &mut err,
            terminal: false,
            allow_http: false,
        };
        let fails = async |_: &None, _: &mut Console<'_>| Err(anyhow::anyhow!("row \x1b]0;x\x07"));
        assert_eq!(parsed(["x".into()].into_iter(), &mut c, fails).await, 1);
        let err = String::from_utf8(err).unwrap();
        assert_eq!(err, "Error: row \\u{1b}]0;x\\u{7}\n");
    }
}

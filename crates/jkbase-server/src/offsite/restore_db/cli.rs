//! The `restore-db` command line. As for `restore-files`: no key is ever an argument or printed,
//! the report goes to standard output, errors to standard error. It asks nothing: it replaces and
//! deletes nothing.

use super::super::restore::Opener;
use super::super::restore::cli::{
    Console, age, clean, on_process, open_control, parsed, recovery_key, utc,
};
use super::super::restore::install::check_owner;
use super::super::restore::interrupt::{self, Interrupt};
use super::super::restore::pick::{Picked, registered};
use super::super::restore::room::Free;
use super::super::{config, now_unix};
use super::choose::{self, Newest, Whose};
use super::place::{Placed, Placer, backup_id, clear, discard, not_placed};
use crate::db_backup_store::BackupStore;
use anyhow::{Context, Result, bail};
use clap::Parser;
use jkbase_control::store::{BackupCopy, Store};
use jkbase_seal::HostKey;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

/// Bring managed databases' off-host copies back into this machine's own backup store. Stop
/// jkbase-server first. Nothing is put into a database: once the server runs and a project has
/// been deployed, its owner does that with `jkbase db restore`.
/// Without --newest, --record or --all, the copies are listed. See docs/restore-control.md.
#[derive(Parser)]
#[command(name = "jkbase-server restore-db")]
struct Args {
    #[arg(long, default_value = "/var/jkbase")]
    data_dir: PathBuf,

    /// The server's --backup-config file.
    #[arg(long, env = "JKBASE_BACKUP_CONFIG")]
    backup_config: PathBuf,

    /// The server's --domain.
    #[arg(long, default_value = "jkbase.app")]
    domain: String,

    /// Without it, the projects that lost a database are listed.
    #[arg(long)]
    project: Option<String>,

    /// Bring back the newest copy of the project's database that no check found bad.
    #[arg(long, requires = "project", conflicts_with = "record")]
    newest: bool,

    /// Bring back this copy, by its record's name in the list.
    #[arg(long, requires = "project")]
    record: Option<String>,

    /// Bring back the newest such copy for every project that lost its database.
    #[arg(long, conflicts_with_all = ["project", "newest", "record"])]
    all: bool,

    /// Take the copy named by --record though a check found it bad.
    // Clap waives what is required if it conflicts with something given: so both.
    #[arg(long, requires = "record", conflicts_with_all = ["newest", "all"])]
    accept_bad: bool,

    /// Open the copy with the recovery key in this file ("-": standard input) instead of the
    /// host key. Needed for a copy of a deleted project, and for old ones.
    #[arg(long)]
    recovery_key_file: Option<PathBuf>,

    /// Delete this backup, which restore-db placed and nobody needs any more.
    #[arg(long, requires = "project", value_name = "BACKUP_ID",
          conflicts_with_all = ["newest", "record", "all", "recovery_key_file"])]
    discard: Option<String>,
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
    let control = open_control(&args.data_dir)?;
    check_owner(&args.data_dir)?;
    let backups = BackupStore::new(&args.data_dir);
    // Before anything else: a run that was cut off may have left a tenant's database.
    clear(&backups)?;
    if args.all {
        let projects = choose::that_lost_one(&control)?;
        if projects.is_empty() {
            writeln!(c.out, "No project lost a database there are copies of.")?;
            return Ok(());
        }
        return all(args, c, stop, &control, backups, &projects).await;
    }
    let Some(project) = args.project.as_deref() else {
        return lost(c.out, &choose::that_lost_one(&control)?);
    };
    if let Some(id) = &args.discard {
        discard(&control, &backups, project, id).await?;
        writeln!(c.out, "Backup {id} of project {project} is deleted.")?;
        return Ok(());
    }
    if !args.newest && args.record.is_none() {
        return list(c.out, &control, project);
    }
    let now = now_unix();
    stop.idle(not_placed(project));
    let (newest, with) = match chosen(args, project, &control, now, c) {
        Ok(d) => d,
        Err(e) => return Err(ended(c, &not_placed(project), e)),
    };
    let placer = with.placer(&control, backups, stop, now);
    let row = one(c, &placer, &newest).await?;
    next(c.out, &[(project.to_string(), row)])
}

/// The copy asked for, and what opens it.
fn chosen(
    args: &Args,
    project: &str,
    control: &Store,
    now: u64,
    c: &mut Console<'_>,
) -> Result<(Newest, Opened)> {
    let newest = match &args.record {
        Some(record) => Newest {
            picked: choose::by_record(control, project, record, args.accept_bad)?,
            passed_over: 0,
        },
        None => choose::newest(control, project, false, now)?,
    };
    Ok((newest, Opened::new(args, c)?))
}

/// What opens the copies, and where they are.
struct Opened {
    setup: config::RestoreSetup,
    opener: Opener,
}

impl Opened {
    fn new(args: &Args, c: &mut Console<'_>) -> Result<Self> {
        let setup = config::load_for_restore(&args.backup_config, &args.domain, c.allow_http)?;
        let opener = match &args.recovery_key_file {
            Some(p) => Opener::Recovery(recovery_key(p, c.input)?),
            None => Opener::Host(
                HostKey::load(&setup.host_key_file)
                    .with_context(|| format!("host key {}", setup.host_key_file.display()))?,
            ),
        };
        Ok(Self { setup, opener })
    }

    fn placer<'a>(
        &'a self,
        control: &'a Store,
        backups: BackupStore,
        interrupt: &'a Interrupt,
        now: u64,
    ) -> Placer<'a> {
        Placer {
            control,
            backups,
            // Databases go to no other bucket.
            s3: &self.setup.nightly,
            opener: &self.opener,
            interrupt,
            now,
            disk: &Free::at,
            #[cfg(test)]
            after: &|_| Ok(()),
        }
    }
}

/// Say how things stand, and hand on why.
fn ended(c: &mut Console<'_>, ending: &str, cause: anyhow::Error) -> anyhow::Error {
    // Nowhere left to say that this failed.
    let _ = writeln!(c.err, "\n{ending}\n");
    cause
}

/// Place one and say so; returns its id.
async fn one(c: &mut Console<'_>, placer: &Placer<'_>, newest: &Newest) -> Result<String> {
    let picked = &newest.picked;
    let placed = match placer.place(picked).await {
        Ok(p) => p,
        Err(f) => return Err(ended(c, &f.ending, f.cause)),
    };
    report(c.out, picked, &placed, newest.passed_over, placer.now)?;
    Ok(placed.row.backup_id)
}

/// Every one of `projects`, whatever becomes of the others.
async fn all(
    args: &Args,
    c: &mut Console<'_>,
    stop: &Interrupt,
    control: &Store,
    backups: BackupStore,
    projects: &[String],
) -> Result<()> {
    let now = now_unix();
    let with = Opened::new(args, c)?;
    let placer = with.placer(control, backups, stop, now);
    let (mut placed, mut failed) = (Vec::new(), Vec::new());
    for project in projects {
        stop.idle(not_placed(project));
        let done = match choose::newest(control, project, true, now) {
            Ok(newest) => one(c, &placer, &newest).await,
            Err(e) => Err(ended(c, &not_placed(project), e)),
        };
        match done {
            Ok(id) => placed.push((project.clone(), id)),
            Err(e) => {
                writeln!(
                    c.err,
                    "Project {project} failed: {}",
                    clean(&format!("{e:#}"))
                )?;
                failed.push(project.as_str());
            }
        }
        if stop.asked() {
            next(c.out, &placed)?;
            bail!(
                "stopped as told, after {} of {} projects: run this again for the rest",
                placed.len() + failed.len(),
                projects.len()
            );
        }
    }
    next(c.out, &placed)?;
    if !failed.is_empty() {
        bail!(
            "no backup was placed for {} of {} projects: {}. Why is said above; run this again \
             once that is put right, or for one at a time with --project",
            failed.len(),
            projects.len(),
            failed.join(", ")
        );
    }
    Ok(())
}

fn checked(c: &BackupCopy) -> &'static str {
    match c.verdict {
        None => "not checked",
        Some(v) if v.good => "checked good",
        Some(_) => "checked BAD",
    }
}

fn report(
    out: &mut dyn Write,
    picked: &Picked,
    placed: &Placed,
    passed_over: usize,
    now: u64,
) -> Result<()> {
    let (project, copy, row) = (&picked.project.id, &picked.copy, &placed.row);
    let id = &row.backup_id;
    if placed.already {
        writeln!(
            out,
            "Project {project}: backup {id} is already here, whole."
        )?;
        if let Some(ms) = row.off_host.as_ref().and_then(|o| o.restored_at_ms) {
            writeln!(
                out,
                "  It was restored into the database {}.",
                utc(ms / 1000)
            )?;
        }
    } else {
        writeln!(
            out,
            "Project {project}: placed as backup {id}, {} bytes.",
            row.size_bytes
        )?;
    }
    writeln!(
        out,
        "  The copy was taken {}, {} ago ({}).",
        utc(copy.taken_unix),
        age(now.saturating_sub(copy.taken_unix)),
        checked(copy)
    )?;
    if passed_over > 0 {
        writeln!(
            out,
            "  NOT the newest: {passed_over} newer were passed over, found BAD or dated in the \
             future."
        )?;
    }
    Ok(())
}

/// What to do once these (project, backup) are placed.
fn next(out: &mut dyn Write, placed: &[(String, String)]) -> Result<()> {
    if placed.is_empty() {
        return Ok(());
    }
    writeln!(
        out,
        "\nNo database is restored yet. Once the server runs and the project has been deployed \
         again, its owner, logged in as such, runs:"
    )?;
    for (project, id) in placed {
        writeln!(out, "  jkbase db restore {id} --project {project}")?;
    }
    writeln!(
        out,
        "That replaces what the project's database holds by then. The backup is kept until it is \
         done, unless the project is deleted."
    )?;
    Ok(())
}

fn lost(out: &mut dyn Write, projects: &[String]) -> Result<()> {
    writeln!(
        out,
        "{} projects lost a database there are copies of{}",
        projects.len(),
        if projects.is_empty() { "." } else { ":" }
    )?;
    for p in projects {
        writeln!(out, "  {p}")?;
    }
    if !projects.is_empty() {
        writeln!(
            out,
            "Bring back the newest copy of each with --all, or list one's copies with --project."
        )?;
    }
    Ok(())
}

fn list(out: &mut dyn Write, control: &Store, project: &str) -> Result<()> {
    let now = now_unix();
    registered(control, project)?;
    let found = choose::copies(control, project)?;
    if found.is_empty() {
        writeln!(
            out,
            "No copies of a database of project {project} in the catalogue."
        )?;
    }
    for f in &found {
        let c = &f.copy;
        let size = c.main.as_ref().map_or_else(
            || "opens only with the recovery key".to_string(),
            |m| format!("{} bytes", m.data_size),
        );
        let whose = match f.whose {
            Whose::Current => "of the database it has now",
            Whose::Lost => "of the database it LOST",
            Whose::Dropped => "of a database its owner dropped",
            Whose::Deleted => "of a deleted project of this name (needs the recovery key)",
        };
        let id = backup_id(c);
        let here = match control.get_db_backup(project, &id)? {
            Some(_) => format!(", here as {id}"),
            None => String::new(),
        };
        writeln!(
            out,
            "{}  taken {}, {} ago  {size}, {}, {whose}{here}",
            c.record.name.escape_debug(),
            utc(c.taken_unix),
            age(now.saturating_sub(c.taken_unix)),
            checked(c)
        )?;
    }
    Ok(())
}

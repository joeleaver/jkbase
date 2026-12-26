//! The `restore-db` command line. As for `restore-files`: no key is ever an argument or printed,
//! the report goes to standard output, errors to standard error. It asks nothing: it replaces and
//! deletes nothing.

use super::super::now_unix;
use super::super::restore::by_hand::{Opened, ended, quoted, say_passed_over};
use super::super::restore::cli::{
    Console, ONLY_KNOWN, age, clean, on_process, open_control, parsed, utc,
};
use super::super::restore::install::check_owner;
use super::super::restore::interrupt::{self, Interrupt};
use super::super::restore::pick::{checked, registered};
use super::super::restore::room::Free;
use super::choose::{self, Back, Newest, Typed, Whose, command_for};
use super::place::{Placed, Placer, backup_id, clear, discard, not_placed, restore_command};
use crate::db_backup_store::BackupStore;
use anyhow::{Result, bail};
use clap::Parser;
use jkbase_control::store::{BackupStatus, DbBackup, Store};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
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

    /// Bring back the newest such copy for every project that lost its database, but not of one
    /// that came back with its app's disk (restore-disk).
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

impl Args {
    /// What to type for the same machine and keys, for messages that say what to run next.
    fn command(&self) -> Typed {
        let path = |p: &Path| quoted(&p.display().to_string());
        let mut line = format!(
            "jkbase-server restore-db --data-dir {} --domain {} --backup-config {}",
            path(&self.data_dir),
            quoted(&self.domain),
            path(&self.backup_config)
        );
        if let Some(key) = &self.recovery_key_file {
            line += &format!(" --recovery-key-file {}", path(key));
        }
        Typed {
            line,
            recovery_key: self.recovery_key_file.is_some(),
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

pub(in crate::offsite) async fn run_with(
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
            return lost(c.out, args, &control, &projects);
        }
        return all(args, c, stop, &control, backups, projects).await;
    }
    let Some(project) = args.project.as_deref() else {
        return lost(c.out, args, &control, &choose::that_lost_one(&control)?);
    };
    if let Some(id) = &args.discard {
        discard(&control, &backups, project, id).await?;
        writeln!(c.out, "Backup {id} of project {project} is deleted.")?;
        return Ok(());
    }
    if !args.newest && args.record.is_none() {
        return list(c.out, args, &control, &backups, project);
    }
    let now = now_unix();
    stop.idle(not_placed(project));
    let (newest, with) = match chosen(args, project, &control, now, c) {
        Ok(d) => d,
        Err(e) => return Err(ended(c, &not_placed(project), e)),
    };
    let back = choose::came_back(&control, &args.data_dir, project, now)?;
    if let Some(back) = back.filter(|b| b.item == newest.picked.item) {
        warn_back(c.out, project, &back, newest.picked.copy.taken_unix)?;
    }
    let placer = placer(&with, &control, backups, stop, now);
    let (placed, done) = one(c, &placer, &newest).await;
    next(c.out, placed.as_slice())?;
    done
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
            passed_over: Vec::new(),
        },
        None => choose::newest(control, project, false, now, &args.command())?,
    };
    Ok((newest, open(args, c)?))
}

fn open(args: &Args, c: &mut Console<'_>) -> Result<Opened> {
    let key = args.recovery_key_file.as_deref();
    Opened::new(&args.backup_config, &args.domain, key, c)
}

/// Places on this machine what `with` opens.
fn placer<'a>(
    with: &'a Opened,
    control: &'a Store,
    backups: BackupStore,
    interrupt: &'a Interrupt,
    now: u64,
) -> Placer<'a> {
    Placer {
        control,
        backups,
        // Databases go to no other bucket.
        s3: &with.setup.nightly,
        opener: &with.opener,
        interrupt,
        now,
        disk: &Free::at,
        #[cfg(test)]
        after: &super::tests::after,
    }
}

/// Place one and say so; returns it if it is in place, whatever failed after that.
async fn one(
    c: &mut Console<'_>,
    placer: &Placer<'_>,
    newest: &Newest,
) -> (Option<DbBackup>, Result<()>) {
    match placer.place(&newest.picked).await {
        Ok(p) => {
            let said = report(c.out, newest, &p, placer.now);
            (Some(p.row), said)
        }
        Err(f) => (f.placed, Err(ended(c, &f.ending, f.cause))),
    }
}

/// The database is here already, on the app's disk: said before a copy of it is placed all the same.
fn warn_back(out: &mut dyn Write, project: &str, back: &Back, taken: u64) -> Result<()> {
    writeln!(
        out,
        "WARNING: project {project}'s database came back with its app's disk, which restore-disk \
         put here {}: as it was {}. This copy of it was taken {}. Restoring it replaces what is on \
         the disk: only if that database doesn't work, or isn't the one that is wanted.",
        utc(back.disk.restored_unix),
        utc(back.disk.taken_unix),
        utc(taken)
    )?;
    Ok(())
}

/// The same, for a project `--all` passes over.
fn say_back(
    out: &mut dyn Write,
    project: &str,
    back: &Back,
    typed: &Typed,
    now: u64,
) -> Result<()> {
    let (disk, copy) = (&back.disk, &back.copy);
    writeln!(
        out,
        "Project {project}: passed over, its database came back with its app's disk, which \
         restore-disk put here {}: as it was {}, {} ago.\n  \
         Its own newest copy was taken {}, {} ago ({}). If the database on the disk doesn't work, \
         bring that back all the same, within 30 days of its upload, as it may be gone after that:\n  {}",
        utc(disk.restored_unix),
        utc(disk.taken_unix),
        age(now.saturating_sub(disk.taken_unix)),
        utc(copy.taken_unix),
        age(now.saturating_sub(copy.taken_unix)),
        checked(copy),
        command_for(copy, project, typed)
    )?;
    if copy.taken_unix > disk.taken_unix {
        writeln!(
            out,
            "  That copy is NEWER than the disk's, by {}: what the app wrote to its database in that \
             time is only in it. If that matters more than having files and database of one moment, \
             bring it back.",
            age(copy.taken_unix - disk.taken_unix)
        )?;
    }
    Ok(())
}

/// Every one of `projects` whose database didn't come back with its app's disk, whatever becomes of
/// the others.
async fn all(
    args: &Args,
    c: &mut Console<'_>,
    stop: &Interrupt,
    control: &Store,
    backups: BackupStore,
    mut projects: Vec<String>,
) -> Result<()> {
    let now = now_unix();
    let mut on_disk = Vec::new();
    for project in &projects {
        let back = choose::came_back(control, &args.data_dir, project, now)?;
        // One that lost another too is for the operator to choose for, as `newest` says.
        if let Some(back) = back
            && !choose::lost_another(control, project, &back)?
        {
            say_back(c.out, project, &back, &args.command(), now)?;
            on_disk.push(project.clone());
        }
    }
    projects.retain(|p| !on_disk.contains(p));
    if projects.is_empty() {
        writeln!(
            c.out,
            "No other project lost a database there are copies of."
        )?;
        return Ok(());
    }
    let with = open(args, c)?;
    let placer = placer(&with, control, backups, stop, now);
    let (mut placed, mut failed, mut untidy) = (Vec::new(), Vec::new(), Vec::new());
    let mut tried = 0;
    for project in &projects {
        tried += 1;
        stop.idle(not_placed(project));
        let (row, done) = match choose::newest(control, project, true, now, &args.command()) {
            Ok(newest) => one(c, &placer, &newest).await,
            Err(e) => (None, Err(ended(c, &not_placed(project), e))),
        };
        if let Err(e) = done {
            // Nowhere left to say that this failed.
            let _ = writeln!(
                c.err,
                "Project {project} failed: {}",
                clean(&format!("{e:#}"))
            );
            match row {
                Some(_) => untidy.push(project.as_str()),
                None => failed.push(project.as_str()),
            }
        }
        if let Some(row) = row {
            placed.push(row);
            // A signal may end the run while the next is fetched.
            let mut so_far = Vec::new();
            next(&mut so_far, &placed)?;
            stop.also(String::from_utf8(so_far)?);
        }
        if stop.asked() {
            break;
        }
    }
    next(c.out, &placed)?;
    let mut ended = Vec::new();
    // Told to stop during the last one, it did all there was to do.
    if tried < projects.len() {
        ended.push(format!(
            "stopped as told, after {tried} of {} projects: run this again for the rest",
            projects.len()
        ));
    }
    if !failed.is_empty() {
        ended.push(format!(
            "no backup was placed for {} of {tried} projects: {}. Why is said above; run this \
             again once that is put right, or for one at a time with --project",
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
    Newest {
        picked,
        passed_over,
    }: &Newest,
    placed: &Placed,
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
    say_passed_over(out, project, passed_over)
}

const GIB: u64 = 1024 * 1024 * 1024;

/// The data disk, in GiB, that restoring a backup of `bytes` takes: the guest holds it twice over
/// while it does (the tar and what it unpacks to, then that and the database made of it), and the
/// file system and the new database need some.
pub(super) fn disk_gib(bytes: u64) -> u64 {
    (bytes.saturating_mul(5) / 2).div_ceil(GIB)
}

/// What to do once these are placed.
pub(super) fn next(out: &mut dyn Write, placed: &[DbBackup]) -> Result<()> {
    if placed.is_empty() {
        return Ok(());
    }
    writeln!(
        out,
        "\nNo database is restored yet. Once the server runs and the project has been deployed \
         again, its owner, logged in as such, runs:"
    )?;
    for b in placed {
        writeln!(out, "  {}", restore_command(&b.project_id, &b.backup_id))?;
    }
    writeln!(
        out,
        "That replaces what the project's database holds by then. The backup is kept until it is \
         done, unless the project is deleted."
    )?;
    let default_gib = crate::data_disk::DATA_DISK_MIB / 1024;
    let large = |b: &&DbBackup| disk_gib(b.size_bytes) > default_gib;
    let mut large = placed.iter().filter(large).peekable();
    if large.peek().is_some() {
        writeln!(
            out,
            "\nBEFORE they are deployed: these don't fit the disk a database has by default, and \
             the restore would fail. In jkbase.toml, under [database], set at least:"
        )?;
    }
    for b in large {
        writeln!(
            out,
            "  size = \"{}GiB\"  for {}, whose backup is of {} bytes",
            disk_gib(b.size_bytes),
            b.project_id,
            b.size_bytes
        )?;
    }
    Ok(())
}

fn lost(out: &mut dyn Write, args: &Args, control: &Store, projects: &[String]) -> Result<()> {
    if projects.is_empty() {
        writeln!(
            out,
            "No project is known to have lost a database there are copies of. {ONLY_KNOWN}"
        )?;
        return Ok(());
    }
    writeln!(
        out,
        "{} projects lost a database there are copies of:",
        projects.len()
    )?;
    let now = now_unix();
    for p in projects {
        match choose::came_back(control, &args.data_dir, p, now)? {
            Some(back) if !choose::lost_another(control, p, &back)? => writeln!(
                out,
                "  {p}  (back with its app's disk, as it was {}: --all passes over it)",
                utc(back.disk.taken_unix)
            )?,
            _ => writeln!(out, "  {p}")?,
        }
    }
    writeln!(
        out,
        "Bring back the newest copy of each with --all, or list one's copies with --project."
    )?;
    Ok(())
}

fn list(
    out: &mut dyn Write,
    args: &Args,
    control: &Store,
    backups: &BackupStore,
    project: &str,
) -> Result<()> {
    let now = now_unix();
    registered(control, project)?;
    let found = choose::copies(control, project)?;
    if found.is_empty() {
        writeln!(
            out,
            "No copies of a database of project {project} in the catalogue. {ONLY_KNOWN}"
        )?;
    }
    let back = choose::came_back(control, &args.data_dir, project, now)?;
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
            Whose::Others => "of a deleted project of this name, of another owner: always refused",
        };
        let id = backup_id(c);
        let file = backups.committed_path(project, &id)?;
        let here = match control.get_db_backup(project, &id)? {
            Some(b) if b.is_damaged() && file.exists() => {
                format!(
                    ", here as {id} but DAMAGED: move {} away, then bring it back again",
                    file.display()
                )
            }
            Some(b) if b.status == BackupStatus::Complete && file.exists() => {
                format!(", here as {id}")
            }
            // Its file only ever comes whole.
            Some(_) if file.exists() => {
                format!(", here as {id} but NOT finished: bring it back again")
            }
            Some(_) => format!(", here as {id} but its file is GONE: bring it back again"),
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
    if let Some(back) = back {
        writeln!(
            out,
            "The database it LOST is back with its app's disk, which restore-disk put here {}: as it \
             was {}. A copy of it is still to be had with --newest or --record.",
            utc(back.disk.restored_unix),
            utc(back.disk.taken_unix)
        )?;
    }
    Ok(())
}

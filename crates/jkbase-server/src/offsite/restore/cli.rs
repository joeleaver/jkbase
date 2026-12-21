//! The `restore-files` command line: arguments, keys, and what the operator is told. No key is
//! ever an argument (argv is world-readable) or printed. Names are tenants' choosing, so they are
//! printed quoted and escaped.

use super::super::{config, now_unix};
use super::{Opener, Outcome, PartsLost, Request, Sources, pick, restore};
use crate::slow_remote::config as slow_config;
use anyhow::{Context, Result, ensure};
use clap::Parser;
use jkbase_control::store::{CopySchedule, Store};
use jkbase_objectstore::NamedObject;
use jkbase_seal::{HostKey, Identity};
use std::io::Read;
use std::path::{Path, PathBuf};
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
}

pub(crate) async fn run() -> Result<()> {
    // Standard output is the report's.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    // `jkbase-server restore-files …`: clap takes the subcommand as the program's name.
    let args = Args::parse_from(std::env::args_os().skip(1));
    let control = open_control(&args.data_dir)?;
    let Some(record) = &args.record else {
        return list(&control, &args.project);
    };
    let setup = config::load_for_restore(&args.backup_config, &args.domain)?;
    let slow = args
        .slow_tier_config
        .as_deref()
        .map(|p| slow_config::load(p, &args.domain))
        .transpose()?;
    let opener = match &args.recovery_key_file {
        Some(p) => Opener::Recovery(recovery_key(p)?),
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
    let req = Request {
        project: &args.project,
        record,
        allow_missing: args.allow_missing,
        now: now_unix(),
        #[cfg(test)]
        crash_after: None,
    };
    let done = restore(&control, &args.data_dir, from, &opener, req).await;
    if let Some(lost) = done
        .as_ref()
        .err()
        .and_then(|e| e.downcast_ref::<PartsLost>())
    {
        objects("can't be restored", &lost.objects);
        println!("First reason: {}. Nothing was changed.", lost.why);
        println!("Try another copy, or add --allow-missing to restore without these.");
    }
    report(done?);
    Ok(())
}

/// Open the server's control store, whose lock a running server holds. Never creates one.
pub(super) fn open_control(data_dir: &Path) -> Result<Store> {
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
fn recovery_key(path: &Path) -> Result<Identity> {
    if path != Path::new("-") {
        return Identity::load(path).with_context(|| format!("recovery key {}", path.display()));
    }
    let mut text = Zeroizing::new(String::with_capacity(16 << 10));
    std::io::stdin()
        .lock()
        .take(16 << 10)
        .read_to_string(&mut text)
        .context("reading the recovery key")?;
    Identity::from_file_text(&text).context("the recovery key on standard input")
}

fn list(control: &Store, project: &str) -> Result<()> {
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
        println!(
            "{}  taken {}  {schedule}, {checked}{of}",
            c.record.name,
            utc(c.taken_unix)
        );
    }
    if !any {
        println!("No copies of project {project:?}'s files in the catalogue.");
    }
    Ok(())
}

fn utc(unix: u64) -> String {
    i64::try_from(unix)
        .ok()
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map_or_else(|| unix.to_string(), |t| t.format("%F %T UTC").to_string())
}

fn objects(what: &str, list: &[NamedObject]) {
    if list.is_empty() {
        return;
    }
    println!("{} objects {what}:", list.len());
    for o in list {
        println!("  {}/{:?} ({} bytes)", o.bucket, o.key, o.size);
    }
}

fn report(done: Outcome) {
    let replaced = match done {
        Outcome::Finished { replaced } => {
            println!("An earlier run had restored the files; its last steps are now done.");
            replaced
        }
        Outcome::Restored(r) => {
            println!("Restored {} objects.", r.objects);
            objects("left out, parts gone or damaged off-host", &r.left_out);
            objects(
                "left out, in the slow tier under the deleted project's key",
                &r.unreadable,
            );
            objects("restored but MISSING their slow-tier copy", &r.slow.missing);
            objects("restored, slow-tier copy not checked", &r.slow.unchecked);
            if let Some(why) = r.slow.unchecked_why {
                println!("Not checked because: {why}");
            }
            r.replaced
        }
    };
    if let Some(dir) = replaced {
        println!(
            "The replaced store is in {}. Delete it once the restore is good.",
            dir.display()
        );
    }
}

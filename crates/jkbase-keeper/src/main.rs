//! The command line: `run` for the daily timer, `new-key` and `public-key` for a person.

use anyhow::Result;
use clap::{Parser, Subcommand};
use jkbase_keeper::keys::{KeyKind, new_key, public_key};
use jkbase_keeper::vm::VmChecker;
use jkbase_keeper::{config, disk, run};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "jkbase-keeper",
    about = "Looks after jkbase's off-host backups"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Extend locks, delete what is due (if the config turns that on), check copies, report.
    Run {
        #[arg(long, default_value = "/etc/jkbase-keeper/config.toml")]
        config: PathBuf,
        /// Print what would be extended and deleted, and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Make a key: the private half goes to a new file, the public half is printed. Needs no
    /// config; the recovery key is made on your own computer, never on the server.
    NewKey {
        #[arg(long, value_enum)]
        kind: KeyKind,
        /// A file that doesn't exist yet.
        #[arg(long)]
        out: PathBuf,
    },
    /// Print the public half of a key file, to compare with a config.
    PublicKey {
        #[arg(long, value_enum)]
        kind: KeyKind,
        file: PathBuf,
    },
    /// Print the systemd drop-in that caps a unit's I/O on the spinning disks under these
    /// directories; nothing if none of them spins. tools/install-keeper-check.sh installs it.
    DiskLimits {
        /// Whatever the disk is.
        #[arg(long)]
        always: bool,
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
    },
}

fn main() -> ExitCode {
    match start(Cli::parse().command) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn start(command: Command) -> Result<ExitCode> {
    match command {
        Command::NewKey { kind, out } => println!("{}", new_key(kind, &out)?),
        Command::PublicKey { kind, file } => println!("{}", public_key(kind, &file)?),
        Command::DiskLimits { always, dirs } => {
            if let Some(text) = disk::drop_in("/sys".as_ref(), &dirs, always)? {
                print!("{text}");
            }
        }
        Command::Run { config, dry_run } => return daily(&config, dry_run),
    }
    Ok(ExitCode::SUCCESS)
}

#[tokio::main(flavor = "current_thread")]
async fn daily(config: &std::path::Path, dry_run: bool) -> Result<ExitCode> {
    tracing_subscriber::fmt().with_ansi(false).init();
    run::refuse_root(config::euid())?;
    let setup = config::load(config)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let checker = VmChecker {
        socket: setup.check_socket.clone(),
        mem_mib: setup.check_mem_mib,
        keep_free: setup.keep_free,
    };
    if dry_run {
        for line in run::dry_run(&setup, Some(&checker), now).await? {
            println!("{line}");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let done = run::run(&setup, Some(&checker), now).await?;
    tracing::info!(
        seq = done.report.seq,
        extended = done.extended,
        deleted_files = done.deleted_files,
        deleted_copies = done.report.gone_copies.len(),
        verdicts = done.report.verdicts.len(),
        "run ended"
    );
    for p in &done.problems {
        tracing::error!("{p}");
    }
    Ok(match done.problems.is_empty() {
        true => ExitCode::SUCCESS,
        false => ExitCode::FAILURE,
    })
}

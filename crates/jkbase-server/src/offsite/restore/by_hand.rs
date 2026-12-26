//! What the commands that bring one thing back by hand (`restore-db`, `restore-disk`) share.

use super::super::config;
use super::Opener;
use super::cli::{Console, recovery_key};
use anyhow::{Context, Result};
use jkbase_seal::HostKey;
use std::io::Write;
use std::path::Path;

/// How many copies passed over are named.
const NAMED: usize = 5;

/// `arg` as a shell takes it for one word.
pub(in crate::offsite) fn quoted(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c);
    if !arg.is_empty() && arg.chars().all(plain) {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

/// What opens the copies, and where they are.
pub(in crate::offsite) struct Opened {
    pub(in crate::offsite) setup: config::RestoreSetup,
    pub(in crate::offsite) opener: Opener,
}

impl Opened {
    pub(in crate::offsite) fn new(
        backup_config: &Path,
        domain: &str,
        recovery_key_file: Option<&Path>,
        c: &mut Console<'_>,
    ) -> Result<Self> {
        let setup = config::load_for_restore(backup_config, domain, c.allow_http)?;
        let opener = match recovery_key_file {
            Some(p) => Opener::Recovery(recovery_key(p, c.input)?),
            None => Opener::Host(
                HostKey::load(&setup.host_key_file)
                    .with_context(|| format!("host key {}", setup.host_key_file.display()))?,
            ),
        };
        Ok(Self { setup, opener })
    }
}

/// Say how things stand, and hand on why.
pub(in crate::offsite) fn ended(
    c: &mut Console<'_>,
    ending: &str,
    cause: anyhow::Error,
) -> anyhow::Error {
    // Nowhere left to say that this failed.
    let _ = writeln!(c.err, "\n{ending}\n");
    cause
}

/// Name the newer copies of `project`'s that were passed over, newest first, and why.
pub(in crate::offsite) fn say_passed_over(
    out: &mut dyn Write,
    project: &str,
    passed_over: &[(String, &'static str)],
) -> Result<()> {
    if !passed_over.is_empty() {
        writeln!(
            out,
            "  NOT the newest: {} newer passed over:",
            passed_over.len()
        )?;
        for (record, why) in passed_over.iter().take(NAMED) {
            writeln!(out, "    {}  {why}", record.escape_debug())?;
        }
        if passed_over.len() > NAMED {
            writeln!(
                out,
                "    and {} older ones: list them with --project {project}",
                passed_over.len() - NAMED
            )?;
        }
    }
    Ok(())
}

//! The whole of a mail store read once, by two commands of the mail server's own program, before
//! it serves: what its listings never touch (its change log, counters, settings, the links to
//! bodies, the search index) is damaged as easily as a letter.
//!
//! `--export` reads every key and value of the parts in [`EXPORTED`]; its files are links to
//! `/dev/null`. `--console` is told to `scan` the rest ([`SCANNED`]): the export leaves the search
//! index out, and has the links to bodies only together with every body.
//!
//! **What it shows is what the store's engine notices** on the way. Neither command decodes a
//! value: one that reads well and says something else is found where the server lists it
//! ([`crate::mail`]), and elsewhere not at all.
//!
//! Each command must say that it read every part, so a program that has other parts, or none of
//! these commands, is no proof.

use crate::judge::Stop;
use crate::mail::{died, unsure};
use anyhow::{Context, Result};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

/// The store's parts, by the letter the server has for each.
const EXPORTED: &str = "abcdefghijlnopqrsuvwx";
const SCANNED: &str = "kmtyz";
/// All families but `blob`, which reads each body.
const FAMILIES: &str = "data,registry,changelog,queue,report,telemetry,tasks";
/// In the program's own root.
const DIR: &str = "tmp/export";
/// How much of a line tells what it is.
const HEAD: usize = 20;

/// The whole store was read: only [`read_whole`] says so.
pub struct WholeRead(());

#[cfg(test)]
impl WholeRead {
    pub fn made_up() -> Self {
        Self(())
    }
}

/// `program` makes a command that runs the mail server in `root`, with room for a log at `log`.
pub fn read_whole(
    root: &Path,
    log: &Path,
    program: impl Fn() -> Command,
) -> Result<WholeRead, Stop> {
    let dir = root.join(DIR);
    std::fs::create_dir_all(&dir).context("the scratch disk")?;
    for part in 'a'..='z' {
        let link = dir.join(format!("subspace_{part}"));
        std::os::unix::fs::symlink("/dev/null", link).context("the scratch disk")?;
    }
    let mut export = program();
    export.args(["--export", &format!("/{DIR}")]);
    exported(export.env("EXPORT_TYPES", FAMILIES), log)?;
    let mut console = program();
    scanned(console.arg("--console"), log)?;
    Ok(WholeRead(()))
}

fn exported(cmd: &mut Command, log: &Path) -> Result<(), Stop> {
    let out = File::create(log).context("the scratch disk")?;
    let err = out.try_clone().context("the scratch disk")?;
    let status = cmd
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .status()
        .context("starting the mail server's export")?;
    if !status.success() {
        return Err(died(status, log));
    }
    let mut said = Vec::new();
    let f = File::open(log).context("the export's words")?;
    f.take(1 << 20)
        .read_to_end(&mut said)
        .context("the export's words")?;
    let said = String::from_utf8_lossy(&said);
    let read = |part| said.contains(&format!("Exporting database to /{DIR}/subspace_{part}."));
    match EXPORTED.chars().all(read) {
        true => Ok(()),
        false => Err(unsure(
            "the mail server's export left a part of its store out",
        )),
    }
}

fn scanned(cmd: &mut Command, log: &Path) -> Result<(), Stop> {
    let err = File::create(log).context("the scratch disk")?;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(err)
        .spawn()
        .context("starting the mail server's console")?;
    let mut script = String::new();
    for part in SCANNED.chars() {
        script += &format!("scan {part}\\x00 {part}{}\n", "\\xff".repeat(64));
    }
    script += "exit\n";
    // One that is gone says why by its status. The script fits in a pipe.
    let _ = child
        .stdin
        .take()
        .context("the console has no input")?
        .write_all(script.as_bytes());
    let out = child.stdout.take().context("the console has no output")?;
    let said = answers(BufReader::with_capacity(1 << 20, out)).context("reading the console");
    if said.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().context("the mail server's console")?;
    let said = said?;
    if !status.success() {
        return Err(died(status, log));
    }
    let want = SCANNED
        .bytes()
        .map(|part| format!("> Scanning from [{part}"))
        .chain(["> Exiting...".into()]);
    match want.map(String::into_bytes).eq(said) {
        true => Ok(()),
        false => Err(unsure(
            "the mail server's console left a part of its store out",
        )),
    }
}

/// The starts of the lines that answer a command. A line of the store's starts with its part's
/// letter and has no newline in it, but may be as long as a value: it isn't kept.
fn answers(mut out: impl BufRead) -> std::io::Result<Vec<Vec<u8>>> {
    let (mut found, mut line) = (Vec::new(), Vec::new());
    loop {
        let b = out.fill_buf()?;
        if b.is_empty() {
            return Ok(found);
        }
        let end = b.iter().position(|c| *c == b'\n');
        let part = &b[..end.unwrap_or(b.len())];
        line.extend(part.iter().take(HEAD - line.len()));
        let n = end.map_or(b.len(), |e| e + 1);
        out.consume(n);
        if end.is_some() {
            // One more than there can be is enough to tell.
            if line.starts_with(b"> ") && found.len() <= SCANNED.len() + 1 {
                found.push(line.clone());
            }
            line.clear();
        }
    }
}

#[cfg(test)]
#[path = "mail_store_tests.rs"]
mod tests;

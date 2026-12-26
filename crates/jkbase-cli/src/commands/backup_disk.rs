//! `jkbase backup disk on|off`: the billed nightly backups of the app's data disk, and the lines
//! `jkbase backup` shows of them. Design: docs/disk-backups-design.md.
//!
//! The price and every cost come from the server; this only words them. **Nothing is said unless
//! the server's answer has `disk`.** Turning them on always shows what it costs and asks, and
//! sends exactly the price it showed: the server refuses another than today's, and the new one is
//! shown and asked about, `--yes` or not.

use super::backup::{INDENT, ago, fetch};
use super::resolve_project_id;
use clap::{Subcommand, ValueEnum};
use jkbase_common::backup::{BackupSummary, printable};
use jkbase_common::disk_backup::{DiskBackup, DiskPricing, SetDiskBackup};
use jkbase_common::slow_tier::{fmt_decimal_bytes as b, fmt_usd as usd};
use std::io::Write;

#[derive(Subcommand)]
pub enum BackupCommand {
    /// Turn the nightly backups of the app's data disk on or off (billed)
    // Out of `--help` until servers offer them.
    #[command(hide = true)]
    Disk {
        state: Switch,
        /// Don't ask; what it costs is still shown
        #[arg(long)]
        yes: bool,
        /// Project name (inferred from jkbase.toml if not specified)
        #[arg(long)]
        project: Option<String>,
        /// Platform API URL
        #[arg(long, default_value = "https://api.jkbase.app")]
        api: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Switch {
    On,
    Off,
}

const NOT_OFFERED: &str = "this server doesn't offer disk backups";

/// What a copy is and isn't, in plain words.
const WHAT_A_COPY_IS: [&str; 4] = [
    "Each copy is the whole disk at one moment, as after a power cut. SQLite and",
    "other databases recover from that; an app that writes files without care might",
    "not. The app pauses twice each night, usually for some milliseconds, never for",
    "over half a second. Up to a day's changes can be lost. Deleted files can stay.",
];

pub(super) async fn run(command: BackupCommand) -> anyhow::Result<()> {
    let BackupCommand::Disk {
        state,
        yes,
        project,
        api,
    } = command;
    let project_id = resolve_project_id(project)?;
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);
    let on = state == Switch::On;
    set(&client, &api, &project_id, on, yes, &mut ask, &mut |line| {
        println!("{line}")
    })
    .await
}

/// Puts `question` to the operator; see [`reply`].
fn ask(question: &str) -> std::io::Result<bool> {
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    if line.is_empty() {
        println!();
    }
    reply(&line)
}

/// What a line read from the operator says: anything but yes is no. No line at all (the end of
/// input) is an error, so that a script isn't told a change was made that wasn't.
fn reply(line: &str) -> std::io::Result<bool> {
    if line.is_empty() {
        return Err(std::io::Error::other("not changed: answer, or pass --yes"));
    }
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

async fn set(
    client: &reqwest::Client,
    api: &str,
    project_id: &str,
    on: bool,
    mut yes: bool,
    ask: &mut dyn FnMut(&str) -> std::io::Result<bool>,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let url = format!("{api}/projects/{project_id}/backup");
    let id = printable(project_id);
    // The price last refused, and what the server said.
    let mut refused: Option<(u64, String)> = None;
    loop {
        let body = fetch(client.get(&url), project_id).await?;
        let summary: BackupSummary = serde_json::from_slice(&body)?;
        let Some(disk) = summary.disk else {
            anyhow::bail!(NOT_OFFERED);
        };
        let price = disk.pricing.micro_usd_per_gb_month;
        if disk.enabled == on {
            let state = if on { "on" } else { "off" };
            say(&format!("Disk backups of '{id}' are already {state}."));
            return Ok(());
        }
        if let Some((old, why)) = refused.take() {
            // Refused for something else than the price: asking again would not help.
            if old == price {
                anyhow::bail!(why);
            }
            say("The price has changed.");
            yes = false;
        }
        let question = if on {
            for line in terms(&id, &disk)? {
                say(&line);
            }
            "Turn disk backups on?"
        } else {
            say(&format!(
                "Turning disk backups of '{id}' off: the copies are deleted about {} days later, \
                 the last good one too.",
                disk.kept_after_off_days
            ));
            "Turn disk backups off?"
        };
        if !yes && !ask(question)? {
            say("Nothing changed.");
            return Ok(());
        }
        let req = SetDiskBackup {
            enabled: on,
            micro_usd_per_gb_month: on.then_some(price),
        };
        let resp = client.post(format!("{url}/disk")).json(&req).send().await?;
        let status = resp.status();
        if status.is_success() {
            let now: DiskBackup = resp.json().await?;
            anyhow::ensure!(now.enabled == on, "the server did not change the setting");
            say(&match on {
                true => format!("Disk backups of '{id}' are on. `jkbase backup` shows the copies."),
                false => format!("Disk backups of '{id}' are off."),
            });
            return Ok(());
        }
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let why = match body["error"].as_str() {
            Some(error) => printable(error),
            None if status == reqwest::StatusCode::NOT_FOUND => NOT_OFFERED.into(),
            None => format!("failed to change disk backups ({status})"),
        };
        if !(on && status == reqwest::StatusCode::CONFLICT) {
            anyhow::bail!(why);
        }
        refused = Some((price, why));
    }
}

/// What the owner agrees to, or why they can't be asked.
fn terms(id: &str, d: &DiskBackup) -> anyhow::Result<Vec<String>> {
    anyhow::ensure!(d.offered, NOT_OFFERED);
    anyhow::ensure!(d.has_disk, "project '{id}' has no data disk to back up");
    let (Some(bytes), Some(month)) = (d.bytes_in_use, d.full_month_micro_usd) else {
        anyhow::bail!(
            "the server couldn't read the disk's size, so the cost isn't known: try later"
        );
    };
    let mut out = vec![
        format!("A nightly copy of the data disk of '{id}', off the server:"),
        format!("  Price:      {}", price(&d.pricing)),
        format!("  In use:     {}", b(bytes)),
        format!(
            "  Cost:       about {} for a whole month at that size, billed from the first copy",
            usd(month)
        ),
        format!(
            "  Turned off: the copies are deleted about {} days later, the last good one too",
            d.kept_after_off_days
        ),
    ];
    out.extend(WHAT_A_COPY_IS.iter().map(|line| format!("  {line}")));
    Ok(out)
}

/// The price to the last micro-dollar: what is agreed to is never a rounded one.
fn price(p: &DiskPricing) -> String {
    let micro = p.micro_usd_per_gb_month;
    let mut fraction = format!("{:06}", micro % 1_000_000);
    while fraction.len() > 2 && fraction.ends_with('0') {
        fraction.pop();
    }
    let per = match p.gb_bytes {
        1_000_000_000 => "GB".into(),
        n => format!("{n} bytes"),
    };
    format!("${}.{fraction} per {per} in use a month", micro / 1_000_000)
}

/// The disk's part of `jkbase backup`. Its copies are listed with the others'.
pub(super) fn section(d: &DiskBackup, now: u64) -> Vec<String> {
    let since = d.since_unix.map(|t| format!(" since {}", ago(t, now)));
    let state = match (d.enabled, d.offered) {
        (true, true) => format!("backups on{}", since.unwrap_or_default()),
        (true, false) => format!(
            "backups on{}, but this server no longer offers them: you can only turn them off",
            since.unwrap_or_default()
        ),
        (false, _) if !d.has_disk => "no data disk to back up".into(),
        (false, _) => "backups off; `jkbase backup disk on` turns them on".into(),
    };
    let mut out = vec![format!("  Disk:       {state}")];
    let mut line = |text: String| out.push(format!("{INDENT}{text}"));
    match d.bytes_in_use {
        Some(bytes) => line(format!("{} in use", b(bytes))),
        None if d.has_disk => line("Bytes in use: unknown (they could not be read)".into()),
        None if d.enabled => line("The project has no data disk now".into()),
        None => {}
    }
    match (d.cost, d.full_month_micro_usd) {
        (Some(c), _) if d.enabled => line(format!(
            "This month: {} so far, about {} for all of it",
            usd(c.so_far_micro_usd),
            usd(c.month_micro_usd)
        )),
        (Some(c), _) => line(format!(
            "This month: {} for the copies made while on",
            usd(c.so_far_micro_usd)
        )),
        (None, _) if d.enabled && d.offered => line("This month: the cost is unknown".into()),
        (None, Some(month)) if !d.enabled => {
            line(format!("About {} a month at that size", usd(month)))
        }
        _ => {}
    }
    if let Some(last) = d.last_attempt.filter(|_| d.enabled) {
        let when = ago(last.at_unix, now);
        line(match last.failed {
            None => format!("The last try, {when}, worked"),
            Some(why) => format!("The last try, {when}, failed: {}", why.text()),
        });
    }
    if d.offered && (d.enabled || d.has_disk) {
        line(format!("Price: {}", price(&d.pricing)));
    }
    if d.enabled {
        line(format!(
            "Turned off, the copies are deleted about {} days later, the last good one too",
            d.kept_after_off_days
        ));
        for text in WHAT_A_COPY_IS {
            line(text.into());
        }
    }
    out
}

#[cfg(test)]
#[path = "backup_disk_tests.rs"]
mod tests;

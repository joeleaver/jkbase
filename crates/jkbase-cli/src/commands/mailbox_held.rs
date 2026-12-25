//! `jkbase mail mailbox held`: the mail that waits for the project's mailboxes.

use clap::Subcommand;
use jkbase_common::backup::printable;
use serde_json::{Value, json};
use std::io::Write;

use super::mailbox::{At, address_segment, date, text};
use super::usage::fmt_bytes;
use super::{api_json, auth_client};

/// Letters in one request; the server takes no more.
const AT_ONCE: usize = 200;

#[derive(Subcommand)]
pub enum HeldCommand {
    /// List mail that couldn't be delivered yet, and mail set aside after 14 days
    List {
        /// Of this mailbox only
        address: Option<String>,
        /// The most letters to show
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[command(flatten)]
        at: At,
    },
    /// Try to deliver letters again, set aside or not: it takes up to 4 hours
    Deliver {
        /// As `held list` shows them
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        ids: Vec<String>,
        /// All of this mailbox's
        #[arg(long, value_name = "ADDRESS")]
        all: Option<String>,
        #[command(flatten)]
        at: At,
    },
    /// Delete letters for good; nobody gets them
    #[command(name = "rm", alias = "delete")]
    Remove {
        /// As `held list` shows them
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        ids: Vec<String>,
        /// All of this mailbox's
        #[arg(long, value_name = "ADDRESS")]
        all: Option<String>,
        /// Don't ask first
        #[arg(short, long)]
        yes: bool,
        #[command(flatten)]
        at: At,
    },
}

fn days(secs: u64) -> String {
    match secs.div_ceil(86_400) {
        1 => "1 day".into(),
        n => format!("{n} days"),
    }
}

/// What a stranger wrote is shown with nothing in it that a terminal acts on.
fn letter_lines(l: &Value) -> String {
    let state = match (l["set_aside"] == true, l["deleted_in_secs"].as_u64()) {
        (true, Some(s)) => format!("set aside, deleted in {} or later", days(s)),
        (true, None) => "set aside".into(),
        _ => "waiting".into(),
    };
    let why = match text(l, "why") {
        "no_room" => "the mailbox is full",
        "refused" => "the mail server doesn't know the mailbox yet",
        "" => "not tried yet",
        _ => "the last try failed",
    };
    let from = match text(l, "from") {
        "" => "(no sender)".into(),
        f => printable(f),
    };
    format!(
        "{}\n  {}  to {}  from {from}  {}\n  {state}: {why}",
        printable(text(l, "id")),
        date(&l["received_unix"]).unwrap_or_default(),
        printable(text(l, "mailbox")),
        fmt_bytes(l["size"].as_u64().unwrap_or(0)),
    )
}

/// Up to `limit` letters, and whether there are more.
async fn letters(
    client: &reqwest::Client,
    url: &str,
    address: Option<&str>,
    limit: usize,
) -> anyhow::Result<(Vec<Value>, bool)> {
    let mut out: Vec<Value> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let want = (limit - out.len()).min(AT_ONCE);
        if want == 0 {
            return Ok((out, true));
        }
        let mut q = vec![("limit", want.to_string())];
        q.extend(address.map(|a| ("mailbox", a.to_string())));
        q.extend(after.take().map(|a| ("after", a)));
        let page: Value = api_json(client.get(url).query(&q).send().await?).await?;
        out.extend(page["letters"].as_array().cloned().unwrap_or_default());
        match page["next"].as_str() {
            Some(n) => after = Some(n.into()),
            None => return Ok((out, false)),
        }
    }
}

pub(super) async fn run_held(cmd: HeldCommand) -> anyhow::Result<()> {
    let client = auth_client()?;
    let (ids, all, at, verb, ask) = match cmd {
        HeldCommand::List { address, limit, at } => {
            let address = address.as_deref().map(address_segment).transpose()?;
            let url = at.url("held")?;
            let (l, more) = letters(&client, &url, address.as_deref(), limit.max(1)).await?;
            if l.is_empty() {
                println!("No mail is waiting.");
            }
            for l in &l {
                println!("{}", letter_lines(l));
            }
            if more {
                println!("There is more: give --limit.");
            }
            return Ok(());
        }
        HeldCommand::Deliver { ids, all, at } => (ids, all, at, "deliver", false),
        HeldCommand::Remove { ids, all, yes, at } => (ids, all, at, "delete", !yes),
    };
    let url = at.url("held")?;
    let ids = match all {
        None => ids,
        Some(address) => {
            let address = address_segment(&address)?;
            let (l, _) = letters(&client, &url, Some(&address), usize::MAX).await?;
            l.iter().map(|l| text(l, "id").to_string()).collect()
        }
    };
    if ids.is_empty() {
        println!("No mail is waiting.");
        return Ok(());
    }
    if ask {
        print!("Delete {} letter(s) for good? [y/N] ", ids.len());
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            println!("Nothing deleted.");
            return Ok(());
        }
    }
    let mut done = 0;
    for ids in ids.chunks(AT_ONCE) {
        let req = client
            .post(format!("{url}/{verb}"))
            .json(&json!({ "ids": ids }));
        let v: Value = api_json(req.send().await?).await?;
        done += v["done"].as_u64().unwrap_or(0);
        for id in v["not_found"].as_array().into_iter().flatten() {
            println!(
                "{}: not waiting any more",
                printable(id.as_str().unwrap_or(""))
            );
        }
    }
    match verb {
        "delete" => println!("{done} letter(s) deleted."),
        _ => println!("{done} letter(s) will be tried again within 4 hours."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_letter_as_printed() {
        let mut l = json!({
            "id": "mb-1.in_1", "mailbox": "jo@a.example", "from": "x\u{1b}[2J@evil.example",
            "size": 2048, "received_unix": 0, "set_aside": false, "why": "no_room",
        });
        let out = letter_lines(&l);
        assert!(out.contains("waiting: the mailbox is full"), "{out}");
        assert!(!out.contains('\u{1b}'), "a sender can't drive the terminal");
        l["set_aside"] = json!(true);
        l["deleted_in_secs"] = json!(86_401);
        l["from"] = json!("");
        let out = letter_lines(&l);
        assert!(
            out.contains("set aside, deleted in 2 days or later"),
            "{out}"
        );
        assert!(out.contains("(no sender)"));
    }
}

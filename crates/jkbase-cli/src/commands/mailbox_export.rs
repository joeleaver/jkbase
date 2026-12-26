//! `jkbase mail mailbox export`: a mailbox into a bucket of the project
//! (docs/managed-mailboxes-design.md §8.5). The server does it by itself: this begins it and looks on,
//! so that stopping this stops no export.
//!
//! All a server says is printed through [`printable`].

use super::auth_client;
use super::mailbox::{At, address_segment, date, text};
use super::usage::fmt_bytes;
use anyhow::{Context, bail};
use jkbase_common::backup::printable;
use reqwest::{RequestBuilder, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

/// What the archive has in it, by what the server says.
fn holds(e: &Value) -> &'static str {
    let has = |what: &str| {
        let all = e["includes"].as_array();
        all.is_some_and(|all| all.iter().any(|i| i == what))
    };
    match has("calendars") && has("contacts") {
        true => {
            "The archive holds the mailbox's letters, calendars and contacts. What others share with \
             it is left out."
        }
        false => "Calendars and contacts aren't in the archive: it holds letters only.",
    }
}

/// How an export is waited for.
struct Patience {
    every: Duration,
    /// Looks in a row that may fail: a server that restarts is back well within them.
    failures: u32,
}

const PATIENCE: Patience = Patience {
    every: Duration::from_secs(2),
    failures: 90,
};

/// How far an export is.
#[derive(Debug, PartialEq)]
enum Look {
    Goes(String),
    Done(String),
    Failed(String),
}

fn look(e: &Value) -> Look {
    let place = printable(&format!("{}/{}", text(e, "bucket"), text(e, "key")));
    match text(e, "state") {
        "waiting" => Look::Goes("waiting: the server makes one export at a time".into()),
        "running" => Look::Goes("running".into()),
        "done" => {
            let letters = e["letters"].as_u64().unwrap_or(0);
            let size = fmt_bytes(e["archive_bytes"].as_u64().unwrap_or(0));
            let count = |what: &str| match e[what].as_u64() {
                Some(n) => format!("{n} {what}, "),
                None => String::new(),
            };
            let others = count("events") + &count("contacts");
            let mut done = format!("done: {letters} letters, {others}{size}, in {place}");
            if e["noticed"] == false {
                done.push_str("\nThe mailbox couldn't be sent a letter that says so.");
            }
            Look::Done(done)
        }
        "failed" => {
            let why = e["why"].as_str().unwrap_or("no reason was given");
            Look::Failed(format!(
                "failed, and there is no archive: {}",
                printable(why)
            ))
        }
        other => Look::Failed(format!(
            "'{}', which this version doesn't know; try jkbase upgrade",
            printable(other)
        )),
    }
}

/// `Err` is final; `Ok(Err)` may be better the next time.
async fn ask(req: RequestBuilder) -> anyhow::Result<anyhow::Result<Value>> {
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(e) => return Ok(Err(e.into())),
    };
    let status = resp.status();
    let body: Option<Value> = resp.json().await.ok();
    if status.is_success() {
        return Ok(body.context("the server's answer makes no sense"));
    }
    let said = body.as_ref().and_then(|b| b["error"].as_str());
    if let Some(said) = said {
        let e = anyhow::anyhow!("{}", printable(said));
        return if status.is_server_error() {
            Ok(Err(e))
        } else {
            Err(e)
        };
    }
    match status {
        // One that has the route says what it doesn't find.
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => {
            bail!("this server can't export mailboxes yet")
        }
        s if s.is_server_error() => Ok(Err(anyhow::anyhow!("the server answered {s}"))),
        s => bail!("the server answered {s}"),
    }
}

pub(super) async fn run_export(
    address: &str,
    bucket: Option<String>,
    at: At,
) -> anyhow::Result<()> {
    let address = address_segment(address)?;
    let url = at.url(&format!("mailboxes/{address}/export"))?;
    let client = auth_client()?;
    let say = &mut |line: &str| println!("{line}");
    match bucket {
        Some(bucket) => follow(&client, &url, &bucket, PATIENCE, say).await,
        None => show(&client, &url, say).await,
    }
}

async fn show(
    client: &reqwest::Client,
    url: &str,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    let last = ask(client.get(url)).await??;
    if last.is_null() {
        say("This mailbox was never exported. To do it: --bucket <name>");
        return Ok(());
    }
    let (Look::Goes(how) | Look::Done(how) | Look::Failed(how)) = look(&last);
    let asked = date(&last["asked_unix"]).unwrap_or_default();
    say(&format!("Export of {asked}: {how}"));
    say(holds(&last));
    Ok(())
}

async fn follow(
    client: &reqwest::Client,
    url: &str,
    bucket: &str,
    patience: Patience,
    say: &mut dyn FnMut(&str),
) -> anyhow::Result<()> {
    // Never sent twice: if the answer is lost, the export may have begun.
    let begun = ask(client.post(url).json(&json!({ "bucket": bucket }))).await?;
    let mut now = begun.context("not known to have begun; without --bucket this command tells")?;
    let id = text(&now, "id").to_string();
    say(holds(&now));
    say("The server goes on by itself: you can stop this, and ask later without --bucket.");
    let (mut said, mut failures) = (String::new(), 0);
    loop {
        match look(&now) {
            Look::Goes(how) if how == said => {}
            Look::Goes(how) => {
                say(&how);
                said = how;
            }
            Look::Done(how) => {
                say(&how);
                return Ok(());
            }
            Look::Failed(how) => bail!("{how}"),
        }
        tokio::time::sleep(patience.every).await;
        match ask(client.get(url)).await? {
            Ok(next) if text(&next, "id") != id => {
                bail!(
                    "another export of this mailbox was begun since; nobody can tell how this one ended"
                )
            }
            Ok(next) => (now, failures) = (next, 0),
            Err(e) => {
                failures += 1;
                if failures > patience.failures {
                    return Err(e.context("the server can't be asked; the export may still go on"));
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "mailbox_export_tests.rs"]
mod tests;

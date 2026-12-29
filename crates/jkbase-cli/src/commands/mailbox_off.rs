//! The ways back out of mailboxes (docs/managed-mailboxes-design.md §8.7): switch them off, delete
//! their mail, and delete a project that has some. What destroys mail wants the project's name typed.

use super::api_json;
use super::mailbox::{At, text};
use anyhow::{Context, bail};
use jkbase_common::backup::printable;
use reqwest::{Client, Response, StatusCode};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

/// Whether the next line of `input` is the project's name. An input that ends says no.
fn named(project: &str, input: &mut impl BufRead) -> anyhow::Result<bool> {
    print!("To confirm, type the project's name: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(line.trim() == project)
}

pub(super) async fn run_disable(client: &Client, at: At) -> anyhow::Result<()> {
    let url = at.url("plane/disable")?;
    let plane: Value = api_json(client.post(url).send().await?).await?;
    println!("{}", now_off(text(&plane, "state")));
    Ok(())
}

/// A project without its approval stays `revoked`: its mail is turned away, not put off.
fn now_off(state: &str) -> &'static str {
    match state {
        "revoked" => {
            "Mailboxes are off already: this project's approval for mail was taken back. Nothing was \
             deleted. Mail that arrives is turned away, and enable works only once the project is \
             approved again."
        }
        _ => {
            "Mailboxes are off. Nothing was deleted: jkbase mail mailboxes enable brings everything \
             back, as soon as the server has the memory free for them.\n\
             Until then nobody can read or send mail. Mail that arrives is put off, and its senders' \
             servers try again, most of them for some days; after that it goes back to its sender."
        }
    }
}

/// `confirm`: the name given with the command, for scripts; else it is asked for.
pub(super) async fn run_delete(
    client: &Client,
    at: At,
    confirm: Option<String>,
    input: &mut impl BufRead,
) -> anyhow::Result<()> {
    let (api, project) = at.of()?;
    let plane = format!("{api}/projects/{project}/mail/plane");
    let state: Value = api_json(client.get(&plane).send().await?).await?;
    if !["off", "revoked"].contains(&text(&state, "state")) {
        bail!(
            "nothing was deleted: switch the mailboxes off first (jkbase mail mailboxes disable)"
        );
    }
    let list = format!("{api}/projects/{project}/mail/mailboxes");
    let list: Vec<Value> = api_json(client.get(list).send().await?).await?;
    println!(
        "This deletes ALL mail of project '{project}' for good: its mailboxes with their letters, \
         calendars, contacts and passwords, and the letters that wait for them or are still \
         to be sent. The project itself, \
         its website, its data and its mail domains stay."
    );
    for m in &list {
        println!("  {}", printable(text(m, "address")));
    }
    let sure = match confirm {
        Some(name) => name == project,
        None => named(&project, input)?,
    };
    if !sure {
        bail!("that isn't the project's name: nothing was deleted");
    }
    let req = client.delete(&plane).json(&json!({ "confirm": project }));
    let resp = req.send().await?;
    if !resp.status().is_success() {
        api_json::<Value>(resp).await?;
    }
    println!("The mailboxes of '{project}' and their mail are deleted.");
    Ok(())
}

/// Delete a project. One that has mailboxes only with `mail_too`, or once its name was typed.
/// Returns what the server says if something of the deleted project takes longer.
pub(super) async fn delete_project(
    client: &Client,
    api: &str,
    id: &str,
    mail_too: bool,
    input: &mut impl BufRead,
) -> anyhow::Result<Option<String>> {
    let url = format!("{api}/projects/{id}");
    let send = |mail_too: bool| {
        let req = client.delete(&url);
        let req = match mail_too {
            true => req.query(&[("delete_mailboxes", "true")]),
            false => req,
        };
        async move {
            req.send()
                .await
                .context("failed to connect to platform API")
        }
    };
    let resp = send(mail_too).await?;
    if resp.status().is_success() {
        return Ok(takes_longer(resp).await);
    }
    let no: Value = resp.json().await.unwrap_or_default();
    if no["code"] != "has_mailboxes" {
        bail!("failed to delete project: {}", why(&no));
    }
    let has = match no["mailboxes"].as_u64() {
        Some(1) => "1 mailbox".into(),
        Some(n) => format!("{n} mailboxes"),
        None => "mailboxes".to_string(),
    };
    println!(
        "Project '{id}' has {has}. Deleting the project deletes ALL mail in them too, for good.\n\
         To keep the mail, stop here."
    );
    if !named(id, input)? {
        bail!("that isn't the project's name: nothing was deleted");
    }
    let resp = send(true).await?;
    if !resp.status().is_success() {
        let no: Value = resp.json().await.unwrap_or_default();
        bail!("failed to delete project: {}", why(&no));
    }
    Ok(takes_longer(resp).await)
}

async fn takes_longer(deleted: Response) -> Option<String> {
    if deleted.status() != StatusCode::ACCEPTED {
        return None;
    }
    let note: Value = deleted.json().await.unwrap_or_default();
    Some(match note["error"].as_str() {
        Some(note) => printable(note),
        None => "some of its cleanup is still to be done".to_string(),
    })
}

fn why(answer: &Value) -> String {
    printable(answer["error"].as_str().unwrap_or("request failed"))
}

#[cfg(test)]
#[path = "mailbox_off_tests.rs"]
mod tests;

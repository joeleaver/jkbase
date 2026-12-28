//! What the last restore of a project's mail did, for its owner and for the operator, and the operator's
//! way to give up what waits in the copy's queue (docs/managed-mailboxes-design.md §7).
//!
//! Who wrote to whom is in the words of the project's own mail server: all of it is printed through
//! [`printable`], whatever the server did with it before.

use super::mail_outbound::{admin_post, project_segment};
use super::mailbox::{At, date, text};
use super::{api_json, auth_client};
use anyhow::{Context, bail};
use jkbase_common::backup::printable;
use serde_json::{Value, json};
use std::io::Write;

fn or_unknown(v: &Value) -> String {
    date(v).unwrap_or_else(|| "an unknown time".into())
}

fn times(n: &Value) -> String {
    match n.as_u64().unwrap_or(0) {
        1 => "once".into(),
        n => format!("{n} times"),
    }
}

/// Why the steps don't get through; `None`: no try failed.
pub(super) fn failure_line(failure: &Value) -> Option<String> {
    failure.is_object().then(|| {
        format!(
            "the steps failed {} since {}, the last time {}: {}",
            times(&failure["times"]),
            or_unknown(&failure["first_unix"]),
            or_unknown(&failure["last_unix"]),
            printable(text(failure, "why"))
        )
    })
}

pub(super) fn dropped_line(dropped: &Value) -> Option<String> {
    dropped.is_object().then(|| {
        format!(
            "all letters in its queue were given up by {}, {}",
            printable(text(dropped, "by")),
            or_unknown(&dropped["asked_unix"])
        )
    })
}

/// The state of a project's mailboxes in words.
pub(super) fn plane_state(plane: &Value) -> String {
    let state = text(plane, "state");
    match plane["restoring"] == true {
        true if ["off", "revoked"].contains(&state) => format!(
            "{state}, with a restore from a copy unfinished: it goes on once the project's mail is on again"
        ),
        true => {
            "being restored from a copy: nobody can read or send mail until that is done, and mail \
                 that arrives waits (see: jkbase mail mailboxes restored)"
                .into()
        }
        false => printable(state),
    }
}

fn letter_line(l: &Value) -> String {
    let from = match l["from"].as_str() {
        None => "an unknown sender".into(),
        Some("") => "(no sender)".into(),
        Some(f) => printable(f),
    };
    let to = l["to"].as_array().into_iter().flatten();
    let mut to: Vec<String> = to.map(|a| printable(a.as_str().unwrap_or(""))).collect();
    if let Some(n) = l["to_more"].as_u64().filter(|n| *n > 0) {
        to.push(format!("at least {n} more"));
    }
    format!(
        "  from {from}  to {}  written {}, cancelled {}",
        to.join(", "),
        or_unknown(&l["queued_unix"]),
        or_unknown(&l["cancelled_unix"])
    )
}

/// `answer`: of the owner's request or the operator's.
fn restored_lines(answer: &Value) -> String {
    let r = &answer["restore"];
    if !r.is_object() {
        return "The mail of this project was never restored from a copy.".into();
    }
    let mut out = format!(
        "Restored {} from a copy taken {}. What arrived or changed in between isn't there.",
        or_unknown(&r["restored_unix"]),
        or_unknown(&r["taken_unix"])
    );
    let mut line = |l: String| {
        out.push('\n');
        out.push_str(&l);
    };
    line(match date(&r["through_unix"]) {
        Some(at) => format!("Open again since {at}."),
        None if r["stopped"] == true => {
            "The restore isn't finished, and the project's mail is switched off: it goes on once that is on again."
                .into()
        }
        None => {
            "It is still being restored: nobody can read or send mail, and mail that arrives waits."
                .into()
        }
    });
    let operator = &r["operator"];
    if let Some(f) = failure_line(&operator["failure"]) {
        line(format!("For the operator: {f}"));
    }
    if let Some(d) = date(&r["queue_dropped_unix"]) {
        line(format!(
            "An operator of the platform gave up everything that waited in the copy {d}, also letters to \
             the project's own mailboxes."
        ));
    }
    if let Some(d) = dropped_line(&operator["queue_dropped"]) {
        line(format!("For the operator: {d}"));
    }
    let letters: Vec<&Value> = r["cancelled"].as_array().into_iter().flatten().collect();
    let more = r["cancelled_more"].as_u64().unwrap_or(0);
    if letters.is_empty() && more == 0 {
        line("No letter was cancelled.".into());
    } else {
        line(
            "Letters that waited in the copy and were cancelled. Each may or may not have been sent before \
             the restore; ask its writer to look, and to send it again if it is missing:"
                .into(),
        );
        letters.iter().for_each(|l| line(letter_line(l)));
        if more > 0 {
            line(format!("  and about {more} more"));
        }
    }
    let remade: Vec<&Value> = r["remade"].as_array().into_iter().flatten().collect();
    let more = r["remade_more"].as_u64().unwrap_or(0);
    if !remade.is_empty() || more > 0 {
        line(
            "Mailboxes the copy didn't have, made again and empty. They need new app passwords:"
                .into(),
        );
        for m in remade {
            line(format!("  {}", printable(m.as_str().unwrap_or(""))));
        }
        if more > 0 {
            line(format!(
                "  and {more} more, deleted since or not readable now"
            ));
        }
    }
    out
}

pub(super) async fn run_restored(at: At) -> anyhow::Result<()> {
    let req = auth_client()?.get(at.url("restore")?);
    println!("{}", restored_lines(&api_json(req.send().await?).await?));
    Ok(())
}

async fn operators(api: &str, token: &str, project: &str) -> anyhow::Result<Value> {
    let id = project_segment(project)?;
    let url = format!("{api}/admin/mail/planes/{id}/restore");
    let req = auth_client()?.get(url).header("X-Admin-Token", token);
    api_json(req.send().await?).await
}

pub(super) async fn run_admin_restored(
    api: &str,
    token: &str,
    project: &str,
) -> anyhow::Result<()> {
    println!("{}", restored_lines(&operators(api, token, project).await?));
    Ok(())
}

/// The restore whose queue may be dropped, by its name.
fn to_drop(answer: &Value) -> anyhow::Result<u64> {
    let r = &answer["restore"];
    if r["restoring"] != true {
        bail!("no restore of this project's mail is under way: nothing was dropped");
    }
    if !r["operator"]["failure"].is_object() {
        bail!("the steps after this restore haven't failed: nothing was dropped");
    }
    let at = r["operator"]["restored_at"].as_u64();
    at.context("invalid API response")
}

/// Shows what stands in the way and has it confirmed by the project's name, unless `yes`.
pub(super) async fn run_drop_queue(
    api: &str,
    token: &str,
    project: &str,
    yes: bool,
) -> anyhow::Result<()> {
    let answer = operators(api, token, project).await?;
    let restored_at = to_drop(&answer)?;
    if let Some(d) = dropped_line(&answer["restore"]["operator"]["queue_dropped"]) {
        println!("{project}: {d}. It isn't asked again.");
        return Ok(());
    }
    println!("{}\n", restored_lines(&answer));
    println!(
        "This deletes EVERY letter still waiting in the restored queue of '{project}', also those to its \
         own mailboxes: nobody gets them, for good. Letters already in a mailbox stay, and so does mail \
         that arrived since and waits on this server. The owner is shown that an operator did it, and when."
    );
    if !yes {
        print!("To confirm, type the project's name: ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim() != project {
            println!("Nothing was dropped.");
            return Ok(());
        }
    }
    let path = format!(
        "/admin/mail/planes/{}/restore/drop-queue",
        project_segment(project)?
    );
    admin_post(api, &path, token, json!({ "restored_at": restored_at })).await?;
    let when = match answer["restore"]["stopped"] == true {
        true => "once the project's mail is on again",
        false => "within a minute",
    };
    println!(
        "On record. The server begins the steps again {when}; look with: jkbase mail admin restored \
         {project}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer() -> Value {
        json!({"restore": {
            "restoring": true, "restored_unix": 1_790_000_000, "taken_unix": 1_789_900_000,
            "through_unix": null, "cancelled_more": 3, "remade_more": 1, "queue_dropped_unix": null,
            "cancelled": [
                {"from": "jo\u{1b}[2J@a.example", "to": ["x\u{202e}@b.example"], "to_more": 2,
                 "queued_unix": 0, "cancelled_unix": null},
                {"from": "", "to": [], "to_more": 0, "queued_unix": null, "cancelled_unix": 1},
            ],
            "remade": ["kim\u{2066}@a.example"],
        }})
    }

    #[test]
    fn the_owner_sees_what_was_cancelled_and_no_terminal_acts_on_it() {
        let out = restored_lines(&answer());
        for part in [
            "still being restored",
            "may or may not have been sent",
            "jo\\u{1b}[2J@a.example",
            "x\\u{202e}@b.example, at least 2 more",
            "(no sender)",
            "and about 3 more",
            "kim\\u{2066}@a.example",
            "and 1 more",
        ] {
            assert!(out.contains(part), "{part}: {out}");
        }
        assert!(!out.contains(['\u{1b}', '\u{202e}', '\u{2066}']), "{out}");
        assert!(!out.contains("operator"), "{out}");
    }

    #[test]
    fn nothing_to_tell_is_told() {
        assert!(restored_lines(&json!({"restore": null})).contains("never restored"));
        let r = json!({"restore": {"restored_unix": 1, "taken_unix": 1, "through_unix": 2,
            "cancelled": [], "cancelled_more": 0, "remade": [], "remade_more": 0,
            "queue_dropped_unix": 2}});
        let out = restored_lines(&r);
        assert!(out.contains("Open again since") && out.contains("No letter was cancelled"));
        assert!(out.contains("An operator of the platform gave up"), "{out}");
    }

    #[test]
    fn only_a_restore_that_failed_is_offered_to_drop() {
        let mut a = answer();
        assert!(to_drop(&a).is_err(), "nothing failed");
        a["restore"]["operator"] = json!({"restored_at": 7, "queue_dropped": null, "failure":
            {"why": "no\u{202e}", "first_unix": 1, "last_unix": 2, "times": 4}});
        assert_eq!(to_drop(&a).unwrap(), 7);
        let out = restored_lines(&a);
        assert!(
            out.contains("failed 4 times since") && out.contains("no\\u{202e}"),
            "{out}"
        );
        a["restore"]["restoring"] = json!(false);
        assert!(to_drop(&a).is_err(), "it is through");
        assert!(to_drop(&json!({"restore": null})).is_err());
    }

    #[test]
    fn a_state_in_plain_words() {
        let p = json!({"state": "starting", "restoring": true});
        assert!(plane_state(&p).starts_with("being restored"));
        let p = json!({"state": "revoked", "restoring": true});
        assert!(plane_state(&p).starts_with("revoked, with a restore"));
        let mut a = answer();
        a["restore"]["stopped"] = json!(true);
        let out = restored_lines(&a);
        assert!(
            out.contains("switched off") && !out.contains("arrives waits"),
            "{out}"
        );
        assert_eq!(
            plane_state(&json!({"state": "on"})),
            "on",
            "an older server"
        );
    }
}

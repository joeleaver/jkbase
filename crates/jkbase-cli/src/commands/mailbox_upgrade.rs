//! `jkbase mail admin upgrade`: has mail servers upgraded, one after the other, and says how each
//! went (docs/managed-mailboxes-design.md §3.6). The server does it by itself: this only begins it
//! and looks on, so that nothing here can stop or lose an upgrade.
//!
//! Why one failed may be in the words of a tenant's own machine: all a server says is printed
//! through [`printable`].

use super::auth_client;
use super::mail_outbound::project_segment;
use super::mailbox::{date, text};
use anyhow::{Context, bail, ensure};
use clap::Args;
use jkbase_common::backup::printable;
use reqwest::{RequestBuilder, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Args)]
pub struct Which {
    /// The projects whose mail servers to upgrade
    #[arg(required_unless_present = "all")]
    projects: Vec<String>,
    /// Every project with mailboxes; those that are switched off or revoked are left out
    #[arg(long, conflicts_with = "projects")]
    all: bool,
    /// Upgrade even if the mail disk from before the last upgrade, kept for 7 days, is still there.
    /// It is deleted for good, however the new upgrade ends. Only for projects you name
    #[arg(long, conflicts_with = "all")]
    give_up_copy: bool,
}

/// How an upgrade is waited for.
struct Patience {
    every: Duration,
    /// Requests in a row that may fail: a server that restarts is back well within them.
    failures: u32,
    /// Looks at one upgrade before it is left to itself.
    looks: u32,
}

const PATIENCE: Patience = Patience {
    every: Duration::from_secs(2),
    failures: 90,
    looks: 1800,
};

/// Where to ask, and to whom to tell it.
struct Run<'a> {
    client: reqwest::Client,
    api: &'a str,
    token: &'a str,
    give_up_copy: bool,
    patience: Patience,
    say: &'a mut dyn FnMut(&str),
}

/// One project's turn.
#[derive(Debug, PartialEq)]
struct Turn {
    project: String,
    /// When its last upgrade was begun, 0 for none. The server begins no other if there was one since.
    after: u64,
    has_copy: bool,
}

/// How far a plane's last upgrade is.
#[derive(Debug, PartialEq)]
enum Look {
    Runs(String),
    /// The new version serves.
    Done(String),
    /// It doesn't, or nobody here can tell.
    Failed(String),
}

pub(super) async fn run_upgrade(which: Which, token: &str, api: &str) -> anyhow::Result<()> {
    let run = Run {
        client: auth_client()?,
        api,
        token,
        give_up_copy: which.give_up_copy,
        patience: PATIENCE,
        say: &mut |line| println!("{line}"),
    };
    let names = (!which.all).then_some(which.projects.as_slice());
    run.all(names).await
}

/// A line on the last upgrade of an operator's `plane`; none if there is none, or the server is from
/// before upgrades.
pub(super) fn last_upgrade(plane: &Value) -> Option<String> {
    let begun = date(&plane["upgrade"]["begun_unix"])?;
    let (Look::Runs(how) | Look::Done(how) | Look::Failed(how)) = look(plane);
    Some(format!("upgrade of {begun}: {how}"))
}

fn or_unsaid(why: &Value) -> String {
    printable(why.as_str().unwrap_or("no reason was given"))
}

fn look(plane: &Value) -> Look {
    let (upgrade, state) = (&plane["upgrade"], text(plane, "state"));
    let why = or_unsaid(&upgrade["why"]);
    let failure = or_unsaid(&plane["failure"]);
    let runs = |phase: &str| Look::Runs(phase.into());
    let is_now = |version: &str| match state {
        "on" => format!("the {version} version serves"),
        "failed" => {
            format!("the {version} version doesn't start ({failure}); the server keeps trying")
        }
        _ => format!("its mailboxes are '{}'", printable(state)),
    };
    match text(upgrade, "step") {
        "asked" => runs("the old version is asked what it holds"),
        "copying" => runs("its mail disk is copied, and the mail server is down"),
        "trying" => runs("the new version is started and checked"),
        "back" if state == "failed" => Look::Failed(format!(
            "it failed ({why}), and the old version can't be put back: {failure}. No mail server \
             runs and nothing was deleted: the mail disk has to be found by hand"
        )),
        "back" => runs("it goes back to the old version"),
        // Only one that a restore ended has a reason.
        "kept" if upgrade["why"].is_string() => {
            Look::Failed(match date(&upgrade["kept_until_unix"]) {
                Some(until) => format!(
                    "{why}. If a mail disk from before the upgrade was kept, it is deleted after {until}"
                ),
                None => why,
            })
        }
        "kept" => Look::Done(match date(&upgrade["kept_until_unix"]) {
            Some(until) => format!("done; the mail disk from before is kept until {until}"),
            None => "done".into(),
        }),
        "went_back" if upgrade["refused"] == true => Look::Failed(format!(
            "refused before anything was changed: {why}. Now {}",
            is_now("old")
        )),
        "went_back" if state == "starting" => Look::Runs(match upgrade["new_stays"] == true {
            true => {
                "the new version stays, though it was interrupted; the mail server starts".into()
            }
            false => format!("put back to the old version: {why}. The mail server starts"),
        }),
        "went_back" if upgrade["new_stays"] == true => {
            let how = format!(
                "done, though it was interrupted; no mail disk from before is kept. Now {}",
                is_now("new")
            );
            match state {
                "on" => Look::Done(how),
                _ => Look::Failed(how),
            }
        }
        "went_back" => Look::Failed(format!(
            "put back to the old version, with the mail it had: {why}. Now {}",
            is_now("old")
        )),
        other => Look::Failed(format!(
            "this command doesn't know the step '{}': the server is newer, get the command line \
             that goes with it (jkbase upgrade)",
            printable(other)
        )),
    }
}

/// Who gets a turn, in which order, and what to say of those who don't. `names`: `None` for all.
fn turns(planes: &[Value], names: Option<&[String]>) -> anyhow::Result<(Vec<Turn>, Vec<String>)> {
    ensure!(
        planes.iter().all(|p| p.get("upgrade").is_some()),
        "this server is older than this command and can't upgrade mail servers"
    );
    let id = |p: &Value| text(p, "project_id").to_string();
    let rests = |p: &Value| matches!(text(p, "state"), "off" | "revoked");
    let mut left_out = Vec::new();
    for name in names.unwrap_or_default() {
        let plane = planes.iter().find(|p| id(p) == *name);
        let plane = plane.with_context(|| {
            format!(
                "'{}' has no mailboxes; no upgrade was begun",
                printable(name)
            )
        })?;
        ensure!(
            !rests(plane),
            "the mailboxes of '{name}' are {}; no upgrade was begun",
            text(plane, "state")
        );
    }
    let mut chosen: Vec<&Value> = planes
        .iter()
        .filter(|p| names.is_none_or(|n| n.contains(&id(p))))
        .collect();
    chosen.sort_by_key(|p| (p["platform_own"] != true, id(p)));
    if names.is_none() && !chosen.iter().any(|p| p["platform_own"] == true) {
        left_out.push("No project has mail on the platform's own domain, to go first.".into());
    }
    chosen.retain(|p| {
        if rests(p) {
            let (id, state) = (printable(&id(p)), text(p, "state"));
            left_out.push(format!("{id}: left out, its mailboxes are {state}"));
        }
        !rests(p)
    });
    let turn = |p: &Value| {
        Ok(Turn {
            project: project_segment(&id(p))?.to_string(),
            after: p["upgrade"]["begun_unix"].as_u64().unwrap_or(0),
            has_copy: p["upgrade"]["step"] == "kept",
        })
    };
    let turns: anyhow::Result<_> = chosen.into_iter().map(turn).collect();
    Ok((turns?, left_out))
}

/// What came back for a request.
enum Answer {
    Is(StatusCode, Value),
    /// The server's word that it won't, printable.
    No(StatusCode, String),
    /// Nothing that says whether it was done.
    Lost(anyhow::Error),
}

const GOES_ON: &str = "an upgrade that was begun goes on without this command: see `jkbase mail \
                       admin planes`, or run this again to look on";

impl Run<'_> {
    fn say(&mut self, project: &str, line: &str) {
        (self.say)(&format!("{project}: {line}"));
    }

    async fn ask(&self, req: RequestBuilder) -> Answer {
        let req = req
            .header("X-Admin-Token", self.token)
            .timeout(Duration::from_secs(60));
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(e) => return Answer::Lost(e.into()),
        };
        let status = resp.status();
        let body: Option<Value> = resp.json().await.ok();
        let error = body.as_ref().and_then(|b| b["error"].as_str());
        let error = error.map(printable);
        match (status, body.as_ref(), error) {
            (s, Some(v), _) if s.is_success() => Answer::Is(s, v.clone()),
            (s, None, _) if s.is_success() => Answer::Lost(anyhow::anyhow!("an answer cut short")),
            (StatusCode::SERVICE_UNAVAILABLE, _, Some(e)) => Answer::No(status, e),
            (s, _, e)
                if s.is_server_error()
                    || matches!(
                        s,
                        StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                    ) =>
            {
                let e = e.unwrap_or_default();
                Answer::Lost(anyhow::anyhow!("the server answered {status} {e}"))
            }
            (_, _, Some(e)) => Answer::No(status, e),
            // What the operator's part of the API says to everybody else.
            (StatusCode::NOT_FOUND, _, None) => Answer::No(
                status,
                "the server doesn't take this admin token, or is older than this command".into(),
            ),
            _ => Answer::No(status, format!("the server answered {status}")),
        }
    }

    /// Ask until there is an answer. Only what may be asked twice. A refusal after a lost answer says
    /// nothing of what the lost one was about.
    async fn ask_on(
        &mut self,
        project: &str,
        req: impl Fn(&Self) -> RequestBuilder,
    ) -> anyhow::Result<Result<(StatusCode, Value), (StatusCode, String)>> {
        let mut failures = 0;
        loop {
            match self.ask(req(self)).await {
                Answer::Is(s, v) => return Ok(Ok((s, v))),
                Answer::No(_, e) if failures > 0 => {
                    bail!("{e}. An earlier answer was lost; {GOES_ON}");
                }
                Answer::No(s, e) => return Ok(Err((s, e))),
                Answer::Lost(e) => {
                    if failures == 0 {
                        self.say(project, "no answer from the server; asking again");
                    }
                    failures += 1;
                    if failures > self.patience.failures {
                        return Err(e.context(format!("no answer from the server; {GOES_ON}")));
                    }
                }
            }
            tokio::time::sleep(self.patience.every).await;
        }
    }

    async fn all(mut self, names: Option<&[String]>) -> anyhow::Result<()> {
        let planes = self.client.get(format!("{}/admin/mail/planes", self.api));
        let planes = match self.ask(planes).await {
            Answer::Is(_, v) => v,
            Answer::No(_, e) => bail!("{e}"),
            Answer::Lost(e) => return Err(e.context("no upgrade was begun")),
        };
        let planes = planes.as_array().context("invalid API response")?;
        let (turns, left_out) = turns(planes, names)?;
        for line in &left_out {
            (self.say)(line);
        }
        if turns.is_empty() {
            (self.say)("There is no mail server to upgrade.");
        }
        for (n, turn) in turns.iter().enumerate() {
            let Err(e) = self.one(turn).await else {
                continue;
            };
            let rest: Vec<&str> = turns[n + 1..].iter().map(|t| t.project.as_str()).collect();
            let rest = match rest.is_empty() {
                true => String::new(),
                false => format!("\nNot begun, for this ended the run: {}", rest.join(", ")),
            };
            return Err(anyhow::anyhow!("{}: {e:#}{rest}", turn.project));
        }
        Ok(())
    }

    /// `Ok`: it has the newest version, by this or from before.
    async fn one(&mut self, turn: &Turn) -> anyhow::Result<()> {
        let project = turn.project.as_str();
        let url = format!("{}/admin/mail/planes/{project}/upgrade", self.api);
        let body = json!({ "give_up_copy": self.give_up_copy, "after_unix": turn.after });
        let begin = |r: &Self| r.client.post(&url).json(&body);
        let (status, mut plane) = match self.ask_on(project, begin).await? {
            Ok(is) => is,
            Err((_, e)) => bail!("no upgrade was begun: {e}"),
        };
        if status != StatusCode::ACCEPTED {
            self.say(project, "has the newest version already");
            return Ok(());
        }
        let begun = plane["upgrade"]["begun_unix"].as_u64();
        let begun = begun.with_context(|| format!("invalid API response; {GOES_ON}"))?;
        self.say(
            project,
            match begun == turn.after {
                true => "its upgrade was at work already; ending this command doesn't end it",
                false => "its upgrade is begun; ending this command doesn't end it",
            },
        );
        if self.give_up_copy && turn.has_copy {
            self.say(
                project,
                "the mail disk kept from the upgrade before is given up",
            );
        }
        let mut said = String::new();
        for _ in 0..self.patience.looks {
            match plane["upgrade"]["begun_unix"].as_u64() {
                Some(b) if b == begun => {}
                Some(_) => bail!("another upgrade was begun since; how this one ended isn't known"),
                None => bail!("its mailboxes were deleted, and the upgrade with them"),
            }
            match look(&plane) {
                Look::Done(how) => {
                    self.say(project, &how);
                    return Ok(());
                }
                Look::Failed(how) => bail!("{how}"),
                Look::Runs(phase) if phase != said => {
                    self.say(project, &phase);
                    said = phase;
                }
                Look::Runs(_) => {}
            }
            tokio::time::sleep(self.patience.every).await;
            plane = match self.ask_on(project, |r| r.client.get(&url)).await? {
                Ok((_, plane)) => plane,
                Err((StatusCode::NOT_FOUND, e)) => bail!("{e}; how the upgrade ended isn't known"),
                Err((_, e)) => bail!("{e}; {GOES_ON}"),
            };
        }
        bail!("still running: {said}. It goes on without this command; run it again to look on")
    }
}

#[cfg(test)]
#[path = "mailbox_upgrade_tests.rs"]
mod tests;

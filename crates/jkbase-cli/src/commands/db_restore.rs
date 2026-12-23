//! `jkbase db restore`: start a restore of the managed database, wait for it, and say how it ended.

use super::resolve_project_id;
use anyhow::{Context, bail};
use serde_json::Value;
use std::io::Write;
use std::time::{Duration, Instant};

/// How a restore is waited for.
struct Patience {
    every: Duration,
    /// Polls in a row that may fail: a server that restarts is back well within them.
    failures: u32,
    /// The server gives a restore up before that, and says so. When, it says as one starts;
    /// an older one after 2 hours.
    total: Duration,
}

const PATIENCE: Patience = Patience {
    every: Duration::from_secs(2),
    failures: 90,
    total: Duration::from_secs(125 * 60),
};

impl Patience {
    /// How long to wait for a server that gives up after `limit` seconds, if it says so.
    fn at_least(&self, limit: Option<u64>) -> Duration {
        const DAY: u64 = 24 * 60 * 60;
        let limit = limit.map(|s| Duration::from_secs(s.min(DAY) + 5 * 60));
        self.total.max(limit.unwrap_or_default())
    }
}

pub(super) async fn run(
    backup_id: String,
    force: bool,
    project: Option<String>,
    api: String,
) -> anyhow::Result<()> {
    let project_id = resolve_project_id(project)?;
    if !force {
        eprint!(
            "This will OVERWRITE the current data of project '{project_id}' with backup \
             '{backup_id}'.\nType the project name to confirm: "
        );
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim() != project_id {
            bail!("confirmation did not match; restore aborted");
        }
    }
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);
    let url = format!("{api}/projects/{project_id}/db/restore");
    let said = restore(&client, &url, &backup_id, &PATIENCE).await?;
    println!("{said}");
    Ok(())
}

/// Restore `backup_id` through `url`; what to tell the owner once it went well, or as far as an
/// older server says.
async fn restore(
    client: &reqwest::Client,
    url: &str,
    backup_id: &str,
    patience: &Patience,
) -> anyhow::Result<String> {
    let resp = client
        .post(url)
        .json(&serde_json::json!({ "backup_id": backup_id }))
        .send()
        .await
        .context("failed to connect to API")?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "failed to start restore: {}",
            printable(body["error"].as_str().unwrap_or("unknown error"))
        );
    }
    let Some(restore_id) = body["restore_id"].as_str() else {
        return Ok(format!(
            "Restore of '{backup_id}' started. The database will briefly restart. This server is \
             too old to say how a restore ends: check your data once the database is back."
        ));
    };
    println!("Restore of '{backup_id}' started. The database will briefly restart.");
    print!("Waiting for it to end");
    let _ = std::io::stdout().flush();
    let total = patience.at_least(body["limit_secs"].as_u64());
    let ended = wait(client, url, restore_id, &Patience { total, ..*patience }).await;
    println!();
    let ended = ended?;
    if ended["status"] != "done" {
        bail!(
            "the restore failed: {}\nCheck the database's data before you rely on it: a restore \
             that fails late may have replaced it already.",
            reason(&ended)
        );
    }
    if ended["maybe_skipped"] == true {
        bail!(
            "the restore of '{backup_id}' ended without an error, but may have changed nothing: \
             this database still runs on an older version of its machine, which skips the backup \
             it restored last and doesn't say so.\nTo be sure, deploy the project, then restore \
             the backup again."
        );
    }
    Ok(format!("Restore complete: {backup_id}"))
}

/// Poll until the restore `restore_id` has ended; its last state.
async fn wait(
    client: &reqwest::Client,
    url: &str,
    restore_id: &str,
    patience: &Patience,
) -> anyhow::Result<Value> {
    const UNKNOWN: &str = "how the restore ended is not known; see `jkbase db backups`";
    let start = Instant::now();
    let mut failures = 0;
    while start.elapsed() < patience.total {
        tokio::time::sleep(patience.every).await;
        print!(".");
        let _ = std::io::stdout().flush();
        let last = match poll(client, url).await {
            Ok(last) => last,
            Err(e) => {
                failures += 1;
                if failures > patience.failures {
                    return Err(e.context(UNKNOWN));
                }
                continue;
            }
        };
        failures = 0;
        if last["restore_id"] != restore_id {
            bail!("another restore was started since, or the project was deleted: {UNKNOWN}");
        }
        if last["status"] != "running" {
            return Ok(last);
        }
    }
    bail!("the restore did not end in time: {UNKNOWN}")
}

/// The project's last restore, `null` if there is none.
async fn poll(client: &reqwest::Client, url: &str) -> anyhow::Result<Value> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    Ok(resp.error_for_status()?.json().await?)
}

/// A line on the project's last restore for `jkbase db backups`; none if there is none, or the
/// server can't say.
pub(super) async fn last(client: &reqwest::Client, url: &str) -> Option<String> {
    describe(&poll(client, url).await.ok()?)
}

fn describe(last: &Value) -> Option<String> {
    let backup = printable(last["backup_id"].as_str()?);
    let at = |key: &str| super::db::fmt_ms(last[key].as_u64().unwrap_or(0));
    Some(match last["status"].as_str()? {
        "running" => format!(
            "Last restore: {backup}, running since {}",
            at("started_at_ms")
        ),
        "done" => format!(
            "Last restore: {backup}, done {}{}",
            at("ended_at_ms"),
            if last["maybe_skipped"] == true {
                " (but it may have changed nothing: deploy the project, then restore it again)"
            } else {
                ""
            }
        ),
        "failed" => format!(
            "Last restore: {backup}, FAILED {}: {}",
            at("ended_at_ms"),
            reason(last)
        ),
        _ => return None,
    })
}

fn reason(restore: &Value) -> String {
    printable(restore["reason"].as_str().unwrap_or("no reason was given"))
}

/// Partly a database machine's words: nothing a terminal would act on, or show out of order. All
/// that a server sends here is ASCII.
fn printable(s: &str) -> String {
    let safe = |c: char| if matches!(c, ' '..='~') { c } else { '?' };
    s.chars().map(safe).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const QUICK: Patience = Patience {
        every: Duration::from_millis(1),
        failures: 2,
        total: Duration::from_secs(20),
    };

    /// A server that gives `answers`, in order and then the last for ever; and the methods asked.
    async fn server(answers: Vec<(u16, Value)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/r", l.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        tokio::spawn(async move {
            for n in 0.. {
                let (mut s, _) = l.accept().await.unwrap();
                let mut req = Vec::new();
                // To the end of the headers, and of the one body there is.
                while !(req.windows(4).any(|w| w == b"\r\n\r\n")
                    && (req.starts_with(b"GET") || req.ends_with(b"}")))
                {
                    let mut buf = [0; 1024];
                    let got = s.read(&mut buf).await.unwrap();
                    assert_ne!(got, 0);
                    req.extend_from_slice(&buf[..got]);
                }
                let method = String::from_utf8_lossy(&req);
                let method = method.split(' ').next().unwrap().to_string();
                log.lock().unwrap().push(method);
                let (code, body) = &answers[n.min(answers.len() - 1)];
                let body = body.to_string();
                let answer = format!(
                    "HTTP/1.1 {code} X\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        (url, asked)
    }

    fn started() -> (u16, Value) {
        let body = json!({ "status": "started", "backup_id": "b", "restore_id": "r1" });
        (202, body)
    }

    fn state(id: &str, status: &str) -> (u16, Value) {
        (
            200,
            json!({ "restore_id": id, "backup_id": "b", "status": status }),
        )
    }

    async fn run(answers: Vec<(u16, Value)>) -> Result<String, String> {
        let (url, _) = server(answers).await;
        restore(&reqwest::Client::new(), &url, "b", &QUICK)
            .await
            .map_err(|e| format!("{e:#}"))
    }

    #[tokio::test]
    async fn it_waits_for_the_end() {
        let running = || state("r1", "running");
        let ok = run(vec![started(), running(), running(), state("r1", "done")]).await;
        assert_eq!(ok.unwrap(), "Restore complete: b");

        let mut failed = state("r1", "failed");
        failed.1["reason"] = json!("disk\x1b[2J full");
        let e = run(vec![started(), running(), failed]).await.unwrap_err();
        assert!(e.starts_with("the restore failed: disk?[2J full\n"), "{e}");

        let mut skipped = state("r1", "done");
        skipped.1["maybe_skipped"] = json!(true);
        let e = run(vec![started(), skipped]).await.unwrap_err();
        assert!(e.contains("may have changed nothing"), "{e}");
        assert!(e.contains("deploy the project"), "{e}");
        assert!(!e.contains("omplete"), "{e}");
    }

    #[test]
    fn a_server_that_takes_longer_is_waited_for() {
        let minutes = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(PATIENCE.at_least(None), minutes(125));
        assert_eq!(PATIENCE.at_least(Some(60)), minutes(125));
        assert_eq!(PATIENCE.at_least(Some(180 * 60)), minutes(185));
        assert_eq!(PATIENCE.at_least(Some(u64::MAX)), minutes(24 * 60 + 5));
    }

    #[tokio::test]
    async fn a_restarting_server_is_waited_for_but_not_for_ever() {
        let down = || (502, json!({ "error": "down" }));
        let up = || state("r1", "running");
        let answers = vec![started(), down(), down(), up(), down(), down()];
        let back = [answers, vec![state("r1", "done")]].concat();
        assert!(run(back).await.is_ok());
        let e = run(vec![started(), down()]).await.unwrap_err();
        assert!(e.contains("not known"), "{e}");
    }

    #[tokio::test]
    async fn an_end_that_cannot_be_known_is_no_success() {
        for other in [state("r2", "done"), (200, Value::Null)] {
            let e = run(vec![started(), other]).await.unwrap_err();
            assert!(e.contains("not known"), "{e}");
        }
        let (url, _) = server(vec![started(), state("r1", "running")]).await;
        let hurried = Patience {
            total: Duration::from_millis(30),
            ..QUICK
        };
        let e = restore(&reqwest::Client::new(), &url, "b", &hurried)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("did not end in time"), "{e}");
    }

    #[tokio::test]
    async fn an_older_server_is_not_asked_and_nothing_is_claimed() {
        let (url, asked) = server(vec![(202, json!({ "status": "started" }))]).await;
        let said = restore(&reqwest::Client::new(), &url, "b", &QUICK).await;
        assert!(said.unwrap().contains("too old to say how a restore ends"));
        assert_eq!(*asked.lock().unwrap(), ["POST"]);
        // It has no such page.
        let (url, _) = server(vec![(405, Value::Null)]).await;
        assert_eq!(last(&reqwest::Client::new(), &url).await, None);
    }

    #[tokio::test]
    async fn a_refusal_is_passed_on() {
        let busy = json!({ "error": "a restore is already in progress for this project" });
        let e = run(vec![(409, busy)]).await.unwrap_err();
        assert!(e.contains("already in progress"), "{e}");
    }

    #[test]
    fn the_last_restore_in_a_line() {
        assert_eq!(describe(&Value::Null), None);
        let mut r = json!({ "backup_id": "b", "status": "failed", "started_at_ms": 1000,
            "ended_at_ms": 2000, "reason": "a\nb\u{202e}c\u{200b}\u{2066}" });
        let line = describe(&r).unwrap();
        assert!(line.starts_with("Last restore: b, FAILED "), "{line}");
        assert!(line.ends_with(": a?b?c??"), "{line}");
        for (status, word) in [("running", "running since"), ("done", "done")] {
            r["status"] = json!(status);
            assert!(describe(&r).unwrap().contains(word));
        }
        r["status"] = json!("done");
        r["maybe_skipped"] = json!(true);
        assert!(describe(&r).unwrap().contains("changed nothing"));
        r["status"] = json!("something new");
        assert_eq!(describe(&r), None);
    }
}

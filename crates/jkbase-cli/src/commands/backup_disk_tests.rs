//! `jkbase backup disk` against made-up answers of the server, and its lines in `jkbase backup`.

use super::*;
use jkbase_common::disk_backup::{DiskCost, PRICING};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const NOW: u64 = 1_000_000_000;
const TOKEN: &str = "login-that-stays-unsaid";

fn disk() -> DiskBackup {
    DiskBackup {
        offered: true,
        enabled: false,
        since_unix: None,
        has_disk: true,
        bytes_in_use: Some(2_000_000_000),
        full_month_micro_usd: Some(600_000),
        cost: None,
        pricing: PRICING,
        kept_after_off_days: 30,
        last_attempt: None,
    }
}

fn on() -> DiskBackup {
    DiskBackup {
        enabled: true,
        since_unix: Some(NOW - 3 * 86_400),
        cost: Some(DiskCost {
            so_far_micro_usd: 120_000,
            month_micro_usd: 580_000,
        }),
        ..disk()
    }
}

fn priced(micro: u64) -> DiskBackup {
    let mut d = disk();
    d.pricing.micro_usd_per_gb_month = micro;
    d
}

fn summary(disk: Option<DiskBackup>) -> (u16, Value) {
    let s = json!({ "project_id": "app", "on": true, "items": [], "not_covered": [],
        "limit": null, "files": null, "disk": disk });
    (200, s)
}

fn answered(d: DiskBackup) -> (u16, Value) {
    (200, serde_json::to_value(d).unwrap())
}

/// What a run did: its outcome, what it said and asked in order, and the bodies it posted.
struct Ran {
    result: Result<(), String>,
    said: String,
    asked: usize,
    posted: Vec<Value>,
}

/// Runs against a server giving `answers` in turn, the operator answering `replies` in turn.
async fn run(on: bool, yes: bool, replies: &[bool], answers: Vec<(u16, Value)>) -> Ran {
    type Posted = Arc<Mutex<Vec<Value>>>;
    let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
    let posted = Posted::default();
    let log = posted.clone();
    let app = axum::Router::new().fallback(move |method: axum::http::Method, body: String| {
        if method == axum::http::Method::POST {
            log.lock()
                .unwrap()
                .push(serde_json::from_str(&body).unwrap());
        }
        let (code, body) = answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("one more request");
        let code = axum::http::StatusCode::from_u16(code).unwrap();
        async move { (code, axum::Json(body)) }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = crate::credentials::authenticated_client(TOKEN);
    let said = Mutex::new(Vec::new());
    let mut replies = replies.iter();
    let mut asked = 0;
    let result = set(
        &client,
        &api,
        "app",
        on,
        yes,
        &mut |q| {
            asked += 1;
            said.lock().unwrap().push(q.to_string());
            Ok(*replies.next().expect("asked once too often"))
        },
        &mut |line| said.lock().unwrap().push(line.to_string()),
    )
    .await
    .map_err(|e| format!("{e:#}"));
    let said = said.into_inner().unwrap().join("\n");
    let all = format!("{said}\n{result:?}");
    assert!(!all.contains(TOKEN), "{all}");
    let posted = posted.lock().unwrap().clone();
    Ran {
        result,
        said,
        asked,
        posted,
    }
}

/// The price, the size, the month's cost and the deletion are told before the question, and what
/// is sent is the price told.
#[tokio::test]
async fn turning_on_tells_the_terms_asks_and_sends_the_price_shown() {
    let mut d = priced(305_000);
    d.kept_after_off_days = 31;
    let ran = run(true, false, &[true], vec![summary(Some(d)), answered(on())]).await;
    ran.result.unwrap();
    assert_eq!(
        ran.posted,
        [json!({ "enabled": true, "micro_usd_per_gb_month": 305_000 })]
    );
    let question = ran.said.find("Turn disk backups on?").unwrap();
    for want in [
        "$0.305 per GB in use a month",
        "In use:     2.00 GB",
        "about $0.60 for a whole month",
        "deleted about 31 days later, the last good one too",
        "as after a power cut",
    ] {
        assert!(
            ran.said.find(want).unwrap() < question,
            "{want}: {}",
            ran.said
        );
    }
    assert!(ran.said.ends_with("`jkbase backup` shows the copies."));
}

#[tokio::test]
async fn no_is_no_and_yes_still_shows_the_terms() {
    let ran = run(true, false, &[false], vec![summary(Some(disk()))]).await;
    ran.result.unwrap();
    assert!(ran.posted.is_empty() && ran.said.ends_with("Nothing changed."));

    let answers = vec![summary(Some(disk())), answered(on())];
    let ran = run(true, true, &[], answers).await;
    ran.result.unwrap();
    assert_eq!((ran.asked, ran.posted.len()), (0, 1));
    assert!(ran.said.contains("$0.30 per GB"), "{}", ran.said);
    assert!(ran.said.contains("about $0.60"), "{}", ran.said);
}

/// `--yes` agreed to the price it showed, not to the next one.
#[tokio::test]
async fn a_changed_price_is_shown_and_asked_again() {
    let changed = (409, json!({ "error": "the price isn't the one" }));
    for reply in [true, false] {
        let mut answers = vec![
            summary(Some(disk())),
            changed.clone(),
            summary(Some(priced(400_000))),
        ];
        answers.extend(reply.then(|| answered(on())));
        let ran = run(true, true, &[reply], answers).await;
        ran.result.unwrap();
        assert_eq!(ran.asked, 1);
        assert!(ran.said.contains("The price has changed."), "{}", ran.said);
        assert!(ran.said.contains("$0.40 per GB"), "{}", ran.said);
        let prices: Vec<_> = ran
            .posted
            .iter()
            .map(|p| &p["micro_usd_per_gb_month"])
            .collect();
        let both = [json!(300_000), json!(400_000)];
        assert_eq!(
            prices,
            both.iter().take(1 + reply as usize).collect::<Vec<_>>()
        );
    }
}

#[test]
fn only_yes_is_yes_and_no_line_is_an_error() {
    for (line, yes) in [
        ("\n", false),
        ("n\n", false),
        ("y\n", true),
        ("YES\n", true),
    ] {
        assert_eq!(reply(line).unwrap(), yes, "{line:?}");
    }
    assert_eq!(
        reply("").unwrap_err().to_string(),
        "not changed: answer, or pass --yes"
    );
}

/// Somebody else turned them on, at a new price, between the refusal and the second look: there is
/// nothing left to agree to.
#[tokio::test]
async fn already_on_is_said_before_a_changed_price() {
    let mut now = on();
    now.pricing.micro_usd_per_gb_month = 400_000;
    let answers = vec![
        summary(Some(disk())),
        (409, json!({ "error": "the price isn't the one" })),
        summary(Some(now)),
    ];
    let ran = run(true, true, &[], answers).await;
    ran.result.unwrap();
    assert!(ran.said.ends_with("are already on."), "{}", ran.said);
    assert!(!ran.said.contains("price has changed"), "{}", ran.said);
}

/// A 409 at the same price is about something else: said, not retried.
#[tokio::test]
async fn another_refusal_is_passed_on_escaped() {
    let busy = (409, json!({ "error": "no\x1b[2J disk" }));
    let answers = vec![summary(Some(disk())), busy, summary(Some(disk()))];
    let ran = run(true, true, &[], answers).await;
    assert_eq!(ran.result.unwrap_err(), "no\\u{1b}[2J disk");
    assert_eq!(ran.posted.len(), 1);

    let ran = run(
        true,
        true,
        &[],
        vec![summary(Some(disk())), (404, Value::Null)],
    )
    .await;
    assert_eq!(ran.result.unwrap_err(), NOT_OFFERED);
}

#[tokio::test]
async fn nobody_is_asked_what_cannot_be_turned_on() {
    let mut bare = disk();
    (bare.has_disk, bare.bytes_in_use, bare.full_month_micro_usd) = (false, None, None);
    let mut unread = disk();
    (unread.bytes_in_use, unread.full_month_micro_usd) = (None, None);
    let mut withdrawn = disk();
    withdrawn.offered = false;
    for (d, want) in [
        (None, NOT_OFFERED),
        (Some(withdrawn), NOT_OFFERED),
        (Some(bare), "no data disk"),
        (Some(unread), "cost isn't known"),
    ] {
        let ran = run(true, true, &[], vec![summary(d)]).await;
        assert!(ran.result.unwrap_err().contains(want), "{want}");
        assert!(ran.posted.is_empty());
    }
    let ran = run(true, true, &[], vec![summary(Some(on()))]).await;
    assert!(ran.said.contains("already on") && ran.posted.is_empty());
    let ran = run(false, true, &[], vec![summary(Some(disk()))]).await;
    assert!(ran.said.contains("already off") && ran.posted.is_empty());
}

#[tokio::test]
async fn turning_off_says_the_copies_go_and_asks_even_when_withdrawn() {
    let mut d = on();
    (d.offered, d.cost, d.full_month_micro_usd) = (false, None, None);
    let ran = run(false, false, &[false], vec![summary(Some(d.clone()))]).await;
    assert!(ran.posted.is_empty());
    assert!(
        ran.said
            .contains("about 30 days later, the last good one too")
    );
    let answers = vec![summary(Some(d)), answered(disk())];
    let ran = run(false, false, &[true], answers).await;
    ran.result.unwrap();
    assert_eq!(ran.posted, [json!({ "enabled": false })]);
}

#[test]
fn the_summary_lines() {
    let text = |d: DiskBackup| section(&d, NOW).join("\n");
    let out = text(on());
    for want in [
        "Disk:       backups on since 3 days ago",
        "2.00 GB in use",
        "This month: $0.12 so far, about $0.58 for all of it",
        "Price: $0.30 per GB in use a month",
        "about 30 days later, the last good one too",
        "as after a power cut",
    ] {
        assert!(out.contains(want), "{want}: {out}");
    }
    let out = text(disk());
    assert!(
        out.contains("backups off; `jkbase backup disk on`"),
        "{out}"
    );
    assert!(out.contains("About $0.60 a month"), "{out}");
    assert!(!out.contains("This month"), "{out}");

    let mut withdrawn = on();
    (
        withdrawn.offered,
        withdrawn.cost,
        withdrawn.full_month_micro_usd,
    ) = (false, None, None);
    let out = text(withdrawn);
    assert!(out.contains("you can only turn them off"), "{out}");
    assert!(!out.contains('$') && !out.contains("disk on"), "{out}");

    let mut bare = disk();
    (bare.has_disk, bare.bytes_in_use, bare.full_month_micro_usd) = (false, None, None);
    let out = text(bare);
    assert_eq!(out, "  Disk:       no data disk to back up");
}

#[test]
fn hidden_from_help_but_there() {
    use clap::Parser;
    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: super::super::Command,
    }
    let parse = |args: &str| Cli::try_parse_from(args.split(' '));
    assert!(parse("jkbase backup disk on --yes --project app").is_ok());
    assert!(parse("jkbase backup --files disk on").is_err());
    let help = parse("jkbase backup --help").err().unwrap().to_string();
    assert!(
        !help.contains("disk on") && !help.contains("Commands:"),
        "{help}"
    );
    assert!(!help.contains("COMMAND"), "{help}");
}

/// When the last copy was tried, and if it failed why, in the common words. Off, none is said.
#[test]
fn the_last_try_is_said() {
    use jkbase_common::disk_backup::{DiskAttempt, DiskCopyFailure};
    let with = |enabled, failed| {
        let last = DiskAttempt {
            at_unix: NOW - 7_200,
            failed,
        };
        let d = DiskBackup {
            last_attempt: Some(last),
            ..if enabled { on() } else { disk() }
        };
        section(&d, NOW).join("\n")
    };
    let worked = with(true, None);
    assert!(
        worked.contains("The last try, 2 hours ago, worked"),
        "{worked}"
    );
    let failed = with(true, Some(DiskCopyFailure::NoRoom));
    let want = "The last try, 2 hours ago, failed: the server had no room to copy it";
    assert!(failed.contains(want), "{failed}");
    assert!(!with(false, None).contains("last try"));
    assert!(!section(&on(), NOW).join("\n").contains("last try"));
}

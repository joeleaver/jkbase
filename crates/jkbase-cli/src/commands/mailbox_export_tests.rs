//! The command against a server that answers as a test says.

use super::*;
use axum::response::{IntoResponse, Response};
use axum::{Router, http::Method};
use std::sync::{Arc, Mutex};

type Told = (Result<(), String>, Vec<String>, Vec<String>);

/// Run it over `answers` in turn, the last one for ever: how it ended, what it said, what it asked.
async fn run(bucket: Option<&str>, answers: Vec<(u16, Option<Value>)>) -> Told {
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let left = Arc::new(Mutex::new(answers));
    let log = asked.clone();
    let app = Router::new().fallback(move |method: Method, body: String| async move {
        log.lock().unwrap().push(format!("{method} {body}"));
        let mut left = left.lock().unwrap();
        let (code, body) = match left.len() {
            1 => left[0].clone(),
            _ => left.remove(0),
        };
        let code = StatusCode::from_u16(code).unwrap();
        let answer: Response = match body {
            Some(b) => (code, axum::Json(b)).into_response(),
            None => code.into_response(),
        };
        answer
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/x", l.local_addr().unwrap());
    let serving = tokio::spawn(async move { axum::serve(l, app).await });
    let mut said = Vec::new();
    let say = &mut |line: &str| said.push(line.to_string());
    let client = reqwest::Client::new();
    let patience = Patience {
        every: Duration::from_millis(1),
        failures: 3,
    };
    let end = match bucket {
        Some(b) => follow(&client, &url, b, patience, say).await,
        None => show(&client, &url, say).await,
    };
    serving.abort();
    let asked = asked.lock().unwrap().clone();
    (end.map_err(|e| format!("{e:#}")), said, asked)
}

fn at(state: &str) -> Value {
    json!({"id": "export-1", "state": state, "bucket": "b", "key": "k.tar", "letters": 3,
        "archive_bytes": 2048, "asked_unix": 1, "why": null, "noticed": null})
}

#[tokio::test]
async fn it_looks_on_to_the_end_and_says_what_is_in_it() {
    let answers = ["waiting", "waiting", "running", "done"].map(|s| (200, Some(at(s))));
    let (end, said, asked) = run(Some("b"), answers.into()).await;
    assert_eq!(end, Ok(()));
    assert_eq!(asked[0], r#"POST {"bucket":"b"}"#);
    assert!(asked[1..].iter().all(|a| a == "GET "), "{asked:?}");
    let all = said.join("\n");
    assert!(all.contains("Calendars and contacts aren't in"), "{all}");
    assert!(
        all.ends_with("running\ndone: 3 letters, 2.00 KiB, in b/k.tar"),
        "{all}"
    );
    // From a server that has the others too.
    let answers = ["waiting", "done"].map(|s| {
        let mut e = at(s);
        e["includes"] = json!(["letters", "calendars", "contacts"]);
        (e["events"], e["contacts"]) = (json!(2), json!(0));
        (200, Some(e))
    });
    for bucket in [Some("b"), None] {
        let answers = answers[usize::from(bucket.is_none())..].to_vec();
        let (end, said, _) = run(bucket, answers).await;
        assert_eq!(end, Ok(()));
        let all = said.join("\n");
        assert!(
            all.contains("letters, calendars and contacts. What others"),
            "{all}"
        );
        assert!(
            all.contains("done: 3 letters, 2 events, 0 contacts, 2.00 KiB, in b/k.tar"),
            "{all}"
        );
    }
}

#[tokio::test]
async fn an_export_that_failed_is_an_error_with_its_reason() {
    let mut failed = at("failed");
    failed["why"] = json!("it took over an hour\u{1b}[31m");
    let (end, ..) = run(
        Some("b"),
        vec![(202, Some(at("waiting"))), (200, Some(failed))],
    )
    .await;
    let end = end.unwrap_err();
    assert!(end.contains("no archive: it took over an hour"), "{end}");
    assert!(!end.contains('\u{1b}'), "{end:?}");
}

#[tokio::test]
async fn nothing_a_server_says_reaches_the_terminal_raw() {
    for field in ["bucket", "key", "why", "state"] {
        for state in ["done", "failed", "running"] {
            let mut e = at(state);
            e[field] = json!("x\u{1b}]0;y\u{7}\n");
            let (_, said, _) = run(None, vec![(200, Some(e))]).await;
            assert!(!said.concat().contains(['\u{1b}', '\u{7}']), "{said:?}");
        }
    }
    let refusal = json!({"error": "no\u{1b}[2J"});
    let (end, ..) = run(Some("b"), vec![(409, Some(refusal))]).await;
    assert!(!end.unwrap_err().contains('\u{1b}'));
}

#[tokio::test]
async fn a_server_without_exports_is_named_as_such() {
    for bucket in [Some("b"), None] {
        for code in [404, 405] {
            let (end, ..) = run(bucket, vec![(code, None)]).await;
            assert_eq!(end.unwrap_err(), "this server can't export mailboxes yet");
        }
    }
    let gone = json!({"error": "no such mailbox"});
    let (end, ..) = run(None, vec![(404, Some(gone))]).await;
    assert_eq!(end.unwrap_err(), "no such mailbox");
}

#[tokio::test]
async fn a_server_that_restarts_is_waited_for_and_never_asked_to_begin_twice() {
    let away = || (503, None);
    let answers = vec![
        (202, Some(at("running"))),
        away(),
        away(),
        (200, Some(at("done"))),
    ];
    let (end, _, asked) = run(Some("b"), answers).await;
    assert_eq!(end, Ok(()));
    let (end, _, lost) = run(Some("b"), vec![away()]).await;
    assert!(end.unwrap_err().contains("not known to have begun"));
    for asked in [asked, lost] {
        let posts = asked.iter().filter(|a| a.starts_with("POST")).count();
        assert_eq!(posts, 1, "{asked:?}");
    }
    // For ever is too long.
    let (end, ..) = run(Some("b"), vec![(202, Some(at("running"))), away()]).await;
    assert!(end.unwrap_err().contains("may still go on"));
}

#[tokio::test]
async fn the_end_of_another_export_is_not_taken_for_this_ones() {
    let mut other = at("done");
    other["id"] = json!("export-2");
    let (end, ..) = run(
        Some("b"),
        vec![(202, Some(at("running"))), (200, Some(other))],
    )
    .await;
    assert!(end.unwrap_err().contains("another export"));
}

#[tokio::test]
async fn the_state_alone_begins_nothing() {
    let (end, said, asked) = run(None, vec![(200, Some(Value::Null))]).await;
    assert_eq!(end, Ok(()));
    assert_eq!((said.len(), asked), (1, vec!["GET ".to_string()]));
}

//! Against a server that gives the answers it is told to: what each end of an upgrade is called,
//! what stops a run, and that a lost answer or server neither begins a second one nor hides the first.

use super::*;
use axum::Router;
use axum::extract::State;
use axum::http::{Method, Uri};
use axum::response::{IntoResponse, Response};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const GONE: (u16, Value) = (502, Value::Null);

/// What is asked, and the answers to it in turn.
type Told<A> = Vec<(&'static str, A)>;

/// Answers to give in turn, the last for ever, by `<method> <project>`; `list` for the planes.
#[derive(Default)]
struct Server {
    answers: Mutex<Told<VecDeque<(u16, Value)>>>,
    /// What was asked, but for looks; with its body.
    asked: Mutex<Vec<(String, Value)>>,
    looks: Mutex<u32>,
}

async fn answer(
    State(s): State<Arc<Server>>,
    method: Method,
    uri: Uri,
    headers: axum::http::HeaderMap,
    body: String,
) -> Response {
    assert_eq!(headers["x-admin-token"], "adm");
    let what = match uri.path().strip_prefix("/admin/mail/planes") {
        Some("") => "list".to_string(),
        Some(p) => {
            let p = p.strip_suffix("/upgrade").unwrap().trim_start_matches('/');
            format!("{method} {p}")
        }
        None => panic!("{uri}"),
    };
    match method {
        Method::POST => {
            let body = serde_json::from_str(&body).unwrap();
            s.asked.lock().unwrap().push((what.clone(), body));
        }
        _ => *s.looks.lock().unwrap() += 1,
    }
    let mut answers = s.answers.lock().unwrap();
    let of = answers.iter_mut().find(|(w, _)| *w == what);
    let (_, turns) = of.unwrap_or_else(|| panic!("asked for {what}"));
    let (code, body) = match turns.len() {
        1 => turns[0].clone(),
        _ => turns.pop_front().unwrap(),
    };
    let code = StatusCode::from_u16(code).unwrap();
    match body {
        Value::Null => code.into_response(),
        body => (code, axum::Json(body)).into_response(),
    }
}

/// What a run ended with, what it said, and what it asked for.
struct Ran {
    end: Result<(), String>,
    said: String,
    asked: Vec<(String, Value)>,
    looks: u32,
}

async fn run(names: Option<&[&str]>, give_up_copy: bool, answers: Told<Vec<(u16, Value)>>) -> Ran {
    let answers = answers.into_iter().map(|(w, a)| (w, a.into())).collect();
    let server = Arc::new(Server {
        answers: Mutex::new(answers),
        ..Server::default()
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", l.local_addr().unwrap());
    let app = Router::new().fallback(answer).with_state(server.clone());
    let serving = tokio::spawn(async move { axum::serve(l, app).await });
    let mut said = String::new();
    let run = Run {
        client: reqwest::Client::new(),
        api: &api,
        token: "adm",
        give_up_copy,
        patience: Patience {
            every: Duration::ZERO,
            failures: 2,
            looks: 5,
        },
        say: &mut |line| said += &format!("{line}\n"),
    };
    let names: Option<Vec<String>> = names.map(|n| n.iter().map(|n| n.to_string()).collect());
    let end = run
        .all(names.as_deref())
        .await
        .map_err(|e| format!("{e:#}"));
    serving.abort();
    let asked = std::mem::take(&mut *server.asked.lock().unwrap());
    let looks = *server.looks.lock().unwrap();
    Ran {
        end,
        said,
        asked,
        looks,
    }
}

/// `project`, whose last upgrade was begun at `begun`.
fn at(project: &str, state: &str, begun: u64, step: &str) -> Value {
    json!({
        "project_id": project, "state": state, "failure": null, "platform_own": false,
        "upgrade": {
            "step": step, "begun_unix": begun, "why": null, "refused": false, "new_stays": false,
            "kept_until_unix": (step == "kept").then_some(1_000_000),
        },
    })
}

fn never(project: &str) -> Value {
    let mut p = at(project, "on", 0, "");
    p["upgrade"] = Value::Null;
    p
}

fn with(mut plane: Value, key: &str, is: Value) -> Value {
    let whose = match key {
        "failure" | "platform_own" => &mut plane,
        _ => &mut plane["upgrade"],
    };
    whose[key] = is;
    plane
}

fn list(planes: &[Value]) -> (&'static str, Vec<(u16, Value)>) {
    ("list", vec![(200, json!(planes))])
}

fn begun(project: &str) -> (u16, Value) {
    (202, at(project, "upgrading", 5, "asked"))
}

fn kept(project: &str) -> (u16, Value) {
    (200, at(project, "on", 5, "kept"))
}

#[tokio::test]
async fn it_looks_on_to_the_end() {
    let steps = ["asked", "copying", "copying", "trying"];
    let mut looks: Vec<_> = steps.map(|s| (200, at("a", "upgrading", 5, s))).into();
    looks.push(kept("a"));
    let answers = vec![
        list(&[never("a")]),
        ("POST a", vec![begun("a")]),
        ("GET a", looks),
    ];
    // Of the last look nothing is left for a sixth.
    let ran = run(Some(&["a", "a"]), false, answers).await;
    assert_eq!(ran.end, Err(still_running()), "{}", ran.said);

    let answers = vec![
        list(&[never("a")]),
        ("POST a", vec![begun("a")]),
        ("GET a", {
            let steps = ["copying", "copying", "trying"];
            let mut looks: Vec<_> = steps.map(|s| (200, at("a", "upgrading", 5, s))).into();
            looks.push(kept("a"));
            looks
        }),
    ];
    let ran = run(Some(&["a", "a"]), false, answers).await;
    assert_eq!(ran.end, Ok(()));
    let lines: Vec<_> = ran.said.lines().collect();
    assert_eq!(lines.len(), 5, "each step once: {lines:#?}");
    assert!(lines[0].contains("ending this command doesn't end it"));
    assert!(lines[4].contains("kept until 1970-01-12"), "{lines:#?}");
    let body = json!({"give_up_copy": false, "after_unix": 0});
    assert_eq!(ran.asked, [("POST a".to_string(), body)]);
}

/// The mail disk was restored from a copy meanwhile: that is no success, and there may be no copy.
#[tokio::test]
async fn one_cut_short_by_a_restore_isnt_called_done() {
    let cut = with(at("a", "on", 5, "kept"), "why", json!("the disk was restored"));
    let answers = vec![
        list(&[never("a")]),
        ("POST a", vec![begun("a")]),
        ("GET a", vec![(200, cut)]),
    ];
    let ran = run(Some(&["a", "a"]), false, answers).await;
    let how = ran.end.unwrap_err() + &ran.said;
    assert!(how.contains("the disk was restored"), "{how}");
    assert!(how.contains("If a mail disk from before") && !how.contains("done;"), "{how}");
}

fn still_running() -> String {
    "a: still running: the new version is started and checked. It goes on without this command; \
     run it again to look on"
        .into()
}

/// By what the record says, never "done" for one that isn't.
#[test]
fn each_end_by_its_name() {
    let back = |state| with(at("a", state, 5, "went_back"), "why", json!("no answer"));
    let refused = with(back("on"), "refused", json!(true));
    let stays = |state| with(back(state), "new_stays", json!(true));
    let lost = with(at("a", "failed", 5, "back"), "failure", json!("no disk"));
    let down = with(back("failed"), "failure", json!("no kernel"));
    let failed: [(Value, &[&str]); 7] = [
        (
            refused,
            &[
                "before anything was changed: no answer",
                "the old version serves",
            ][..],
        ),
        (
            back("on"),
            &["back to the old", "no answer", "the old version serves"],
        ),
        (back("revoked"), &["back to the old", "'revoked'"]),
        (down, &["no answer", "doesn't start (no kernel)"]),
        (lost, &["can't be put back: no disk"]),
        (stays("failed"), &["the new version doesn't start"]),
        (at("a", "on", 5, "moving"), &["'moving'", "newer"]),
    ];
    for (plane, words) in failed {
        let Look::Failed(how) = look(&plane) else {
            panic!("{plane}")
        };
        for word in words {
            assert!(how.contains(word), "{how}");
        }
        assert!(last_upgrade(&plane).unwrap().contains(&how));
    }
    let Look::Done(how) = look(&stays("on")) else {
        panic!("the new version serves")
    };
    assert!(how.contains("no mail disk from before is kept"), "{how}");
    // Put back, but not up yet.
    for plane in [
        back("starting"),
        stays("starting"),
        at("a", "revoked", 5, "back"),
    ] {
        assert!(matches!(look(&plane), Look::Runs(_)), "{plane}");
    }
    assert!(
        last_upgrade(&back("starting"))
            .unwrap()
            .contains("the old version: no answer")
    );
    assert!(
        last_upgrade(&stays("starting"))
            .unwrap()
            .contains("the new version stays")
    );
    // None, and a server from before.
    assert_eq!(last_upgrade(&never("a")), None);
    assert_eq!(last_upgrade(&json!({"project_id": "a"})), None);
}

/// Whatever a tenant's machine said, the terminal gets no control of its own.
#[tokio::test]
async fn nothing_a_mail_server_said_reaches_the_terminal_raw() {
    let evil = "x\u{1b}]0;y\u{7}\u{202e}\r\nz";
    let clean = |s: &str| !s.contains(['\u{1b}', '\u{7}', '\u{202e}', '\r']);
    let mut planes = Vec::new();
    for (state, step) in [
        ("on", "went_back"),
        ("failed", "back"),
        ("failed", "went_back"),
    ] {
        let p = with(at("a", state, 5, step), "why", json!(evil));
        let p = with(p, "failure", json!(evil));
        for flag in ["refused", "new_stays"] {
            planes.push(with(p.clone(), flag, json!(true)));
        }
        planes.push(p);
    }
    planes.push(at("a", evil, 5, "went_back"));
    planes.push(at("a", "on", 5, evil));
    for plane in planes {
        let line = last_upgrade(&plane).unwrap();
        assert!(clean(&line) && !line.contains('\n'), "{line:?}");
        let answers = vec![
            list(&[never("a")]),
            ("POST a", vec![begun("a")]),
            ("GET a", vec![(200, plane)]),
        ];
        let ran = run(None, false, answers).await;
        assert!(clean(&ran.said) && clean(&ran.end.err().unwrap_or_default()));
    }
    let refused = vec![(409, json!({"error": evil}))];
    let ran = run(None, false, vec![list(&[never("a")]), ("POST a", refused)]).await;
    assert!(clean(&ran.end.unwrap_err()));
}

/// The platform's own first, then by name; those at rest are named and left out; the first that
/// fails ends it.
#[tokio::test]
async fn a_run_over_all() {
    let own = with(never("z"), "platform_own", json!(true));
    let planes = [
        never("c"),
        at("off", "off", 1, "kept"),
        at("a", "on", 3, "kept"),
        own,
        at("gone", "revoked", 1, "kept"),
        never("b"),
    ];
    let newest = (200, at("a", "on", 3, "kept"));
    let back = with(at("b", "on", 5, "went_back"), "why", json!("no answer"));
    let answers = |b: Vec<(u16, Value)>| {
        vec![
            list(&planes),
            ("POST z", vec![begun("z")]),
            ("GET z", vec![kept("z")]),
            ("POST a", vec![newest.clone()]),
            ("POST b", vec![begun("b")]),
            ("GET b", b),
            ("POST c", vec![begun("c")]),
            ("GET c", vec![kept("c")]),
        ]
    };
    let ran = run(None, false, answers(vec![(200, back)])).await;
    let who = |ran: &Ran| ran.asked.iter().map(|a| a.0.clone()).collect::<Vec<_>>();
    assert_eq!(who(&ran), ["POST z", "POST a", "POST b"]);
    assert_eq!(ran.asked[1].1["after_unix"], 3);
    let end = ran.end.unwrap_err();
    assert!(end.starts_with("b: put back to the old version"), "{end}");
    assert!(
        end.ends_with("Not begun, for this ended the run: c"),
        "{end}"
    );
    for line in [
        "off: left out, its mailboxes are off",
        "gone: left out, its mailboxes are revoked",
        "a: has the newest version already",
    ] {
        assert!(ran.said.contains(line), "{}", ran.said);
    }
    let ran = run(None, false, answers(vec![kept("b")])).await;
    assert_eq!(ran.end, Ok(()));
    assert_eq!(who(&ran), ["POST z", "POST a", "POST b", "POST c"]);
    // Those named, in the same order, and no others.
    let ran = run(Some(&["c", "a", "z"]), false, answers(vec![kept("b")])).await;
    assert_eq!(who(&ran), ["POST z", "POST a", "POST c"]);
}

#[tokio::test]
async fn with_nobody_to_upgrade_it_says_so() {
    for planes in [vec![], vec![at("off", "off", 1, "kept")]] {
        let ran = run(None, false, vec![list(&planes)]).await;
        assert_eq!(ran.end, Ok(()));
        assert!(
            ran.said.contains("no mail server to upgrade"),
            "{}",
            ran.said
        );
    }
}

/// A name that can't be upgraded is found before another's upgrade is begun.
#[tokio::test]
async fn a_wrong_name_begins_nothing() {
    let planes = [never("a"), at("off", "off", 1, "kept")];
    for (names, why) in [
        (["a", "nobody"], "'nobody' has no mailboxes"),
        (["a", "off"], "'off' are off"),
    ] {
        let ran = run(Some(&names), false, vec![list(&planes)]).await;
        let end = ran.end.unwrap_err();
        assert!(
            end.contains(why) && end.contains("no upgrade was begun"),
            "{end}"
        );
        assert_eq!(ran.asked, []);
    }
}

/// The same question again, which begins no second one ([`Turn::after`]).
#[tokio::test]
async fn a_lost_answer_is_asked_for_again() {
    let answers = vec![
        list(&[at("a", "on", 3, "went_back")]),
        (
            "POST a",
            vec![GONE, (500, json!({"error": "x"})), kept_by_post()],
        ),
    ];
    let ran = run(None, false, answers).await;
    assert_eq!(ran.end, Ok(()), "{}", ran.said);
    assert!(ran.said.contains("asking again"));
    let body = json!({"give_up_copy": false, "after_unix": 3});
    assert_eq!(ran.asked, vec![("POST a".to_string(), body); 3]);
}

fn kept_by_post() -> (u16, Value) {
    (202, at("a", "on", 5, "kept"))
}

/// The server restarts in the middle, or doesn't come back; or it is somebody else who answers.
#[tokio::test]
async fn a_lost_server_hides_no_upgrade() {
    let looks = |looks| {
        vec![
            list(&[never("a"), never("b")]),
            ("POST a", vec![begun("a")]),
            ("GET a", looks),
            ("POST b", vec![(200, never("b"))]),
        ]
    };
    let ran = run(None, false, looks(vec![GONE, GONE, kept("a")])).await;
    assert_eq!(ran.end, Ok(()), "{}", ran.said);
    let unknown = [
        (GONE, "goes on without this command"),
        ((404, Value::Null), "isn't known"),
        (
            (401, json!({"error": "who?"})),
            "goes on without this command",
        ),
        ((200, never("a")), "were deleted"),
        ((200, at("a", "on", 6, "kept")), "another upgrade"),
    ];
    for (look, why) in unknown {
        let ran = run(None, false, looks(vec![look])).await;
        let end = ran.end.unwrap_err();
        assert!(end.contains(why) && end.contains("Not begun"), "{end}");
        assert_eq!(ran.asked.len(), 1, "b isn't begun: {end}");
    }
    let broken = (500, json!({"error": "a row can't be read"}));
    let lost = vec![list(&[never("a")]), ("POST a", vec![broken])];
    let ran = run(None, false, lost).await;
    let end = ran.end.unwrap_err();
    assert!(
        end.contains("goes on without") && end.contains("a row can't be read"),
        "{end}"
    );
    assert_eq!(ran.asked.len(), 3);
}

/// The lost answer may have been that it is begun.
#[tokio::test]
async fn a_refusal_after_a_lost_answer_doesnt_say_none_was_begun() {
    let off = (503, json!({"error": "not available"}));
    let answers = vec![list(&[never("a")]), ("POST a", vec![GONE, off])];
    let end = run(None, false, answers).await.end.unwrap_err();
    assert!(
        end.contains("not available") && end.contains("was lost"),
        "{end}"
    );
    assert!(!end.contains("no upgrade was begun"), "{end}");
}

/// Begun by somebody else, or by this command before it was ended.
#[tokio::test]
async fn one_at_work_is_looked_at_to_its_end() {
    let answers = vec![
        list(&[at("a", "upgrading", 5, "copying")]),
        ("POST a", vec![(202, at("a", "upgrading", 5, "copying"))]),
        ("GET a", vec![kept("a")]),
    ];
    let ran = run(None, false, answers).await;
    assert_eq!(ran.end, Ok(()));
    assert!(
        ran.said.contains("at work already") && !ran.said.contains("is begun"),
        "{}",
        ran.said
    );
}

#[tokio::test]
async fn an_older_server_or_a_wrong_token_is_told_apart_from_a_failed_upgrade() {
    let old = json!({"project_id": "a", "state": "on"});
    let ran = run(None, false, vec![list(&[old])]).await;
    assert!(ran.end.unwrap_err().contains("older than this command"));
    let ran = run(None, false, vec![("list", vec![(404, Value::Null)])]).await;
    assert!(ran.end.unwrap_err().contains("admin token"));
    let ran = run(None, false, vec![("list", vec![GONE])]).await;
    assert!(ran.end.unwrap_err().contains("no upgrade was begun"));
    assert_eq!(ran.asked, []);
    // It has mailboxes switched off: its word, once.
    let off = (
        503,
        json!({"error": "managed mailboxes aren't available now"}),
    );
    let ran = run(
        None,
        false,
        vec![list(&[never("a")]), ("POST a", vec![off])],
    )
    .await;
    let end = ran.end.unwrap_err();
    assert!(
        end.contains("no upgrade was begun: managed mailboxes aren't"),
        "{end}"
    );
    assert_eq!((ran.asked.len(), ran.looks), (1, 1));
}

#[tokio::test]
async fn the_kept_copy_is_given_up_only_when_said() {
    let answers = || {
        vec![
            list(&[at("a", "on", 3, "kept")]),
            ("POST a", vec![begun("a")]),
            ("GET a", vec![kept("a")]),
        ]
    };
    for word in [false, true] {
        let ran = run(Some(&["a"]), word, answers()).await;
        assert_eq!(ran.asked[0].1["give_up_copy"], word);
        assert_eq!(ran.said.contains("is given up"), word, "{}", ran.said);
    }
    // Never for all at once.
    #[derive(clap::Parser)]
    struct Line {
        #[command(flatten)]
        which: Which,
    }
    let line = |args: &[&str]| <Line as clap::Parser>::try_parse_from([&["x"], args].concat());
    assert!(line(&["a", "b", "--give-up-copy"]).is_ok_and(|l| l.which.give_up_copy));
    assert!(line(&["--all"]).is_ok_and(|l| l.which.all));
    for wrong in [&[][..], &["--all", "--give-up-copy"], &["a", "--all"]] {
        assert!(line(wrong).is_err(), "{wrong:?}");
    }
}

//! What a VM may answer, and what the host makes of it.

use crate::client::{CALL_TIMEOUT, Client, Dial, Error, MAX_ANSWER};
use crate::fake::{SECRET, request, response};
use crate::ops::{Kind, Op};
use crate::reconcile::reconcile;
use anyhow::Result;
use base64::Engine;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::time::Instant;

type Answer = dyn Fn(&str, &Value) -> String + Send + Sync;

/// Gives this answer, whatever it is, and then holds the line.
#[derive(Clone)]
struct Says {
    answer: Arc<Answer>,
    /// The last request.
    heard: Arc<Mutex<(Vec<u8>, String, Value)>>,
}

impl Dial for Says {
    type Stream = DuplexStream;
    async fn dial(&self) -> Result<DuplexStream> {
        let (ours, mut theirs) = tokio::io::duplex(1 << 16);
        let this = self.clone();
        tokio::spawn(async move {
            let heard = request(&mut theirs).await.unwrap();
            let call = heard.2["methodCalls"][0].clone();
            *this.heard.lock().unwrap() = heard;
            let answer = (this.answer)(call[0].as_str().unwrap(), &call[1]);
            let _ = theirs.write_all(answer.as_bytes()).await;
            std::future::pending::<()>().await;
        });
        Ok(ours)
    }
}

fn says(answer: impl Fn(&str, &Value) -> String + Send + Sync + 'static) -> Client<Says> {
    Client::new(dial(answer), SECRET)
}

fn dial(answer: impl Fn(&str, &Value) -> String + Send + Sync + 'static) -> Says {
    Says {
        answer: Arc::new(answer),
        heard: Arc::default(),
    }
}

/// An orderly answer to the call, with this result.
fn result(method: &str, result: Value) -> String {
    response(&json!({"methodResponses": [[method, result, "0"]]}).to_string())
}

fn is_broken<T: std::fmt::Debug>(said: Result<T, Error>, why: &str) {
    match said {
        Err(Error::Broken(e)) if format!("{e:#}").contains(why) => {}
        other => panic!("not broken by {why:?}: {other:?}"),
    }
}

#[tokio::test]
async fn a_call_names_the_host_and_keeps_the_secret_in_its_header() {
    let dial = dial(|m, _| result(m, json!({"ids": []})));
    let client = Client::new(dial.clone(), SECRET);
    client.call(Op::Ids(Kind::Domain, 0)).await.unwrap();
    let (proxy, head, body) = dial.heard.lock().unwrap().clone();
    assert_eq!(&proxy[..16], b"\r\n\r\n\0\r\nQUIT\n\x21\x11\0\x0c");
    assert_eq!(&proxy[16..20], [172, 16, 0, 1]);
    assert_eq!(&proxy[26..], 8080u16.to_be_bytes());
    assert!(head.starts_with("post /jmap/ http/1.1\r\n"), "{head}");
    assert!(head.contains("\r\nauthorization: basic "), "{head}");
    assert!(!body.to_string().contains(SECRET), "{body}");
}

#[tokio::test(start_paused = true)]
async fn an_answer_is_bounded_in_size_and_time() {
    let ask = Op::Ids(Kind::Account, 0);
    let fill = |n: usize| {
        let empty = result("x:Account/query", json!({"ids": [], "x": ""}));
        let body = empty.split("\r\n\r\n").nth(1).unwrap();
        let more = format!("\"x\":\"{}\"", "a".repeat(n - body.len()));
        response(&body.replace("\"x\":\"\"", &more))
    };
    let largest = fill(MAX_ANSWER);
    says(move |_, _| largest.clone()).call(ask).await.unwrap();
    let larger = fill(MAX_ANSWER + 1);
    let said = says(move |_, _| larger.clone());
    is_broken(said.call(Op::Ids(Kind::Account, 0)).await, "too large");
    // Without a length, and more and more of it.
    let endless = format!(
        "HTTP/1.1 200 OK\r\n\r\n{}",
        " ".repeat(MAX_ANSWER + (1 << 18))
    );
    let said = says(move |_, _| endless.clone());
    is_broken(said.call(Op::Ids(Kind::Account, 0)).await, "too large");
    let head = format!("HTTP/1.1 200 OK\r\nx: {}\r\n\r\n", "a".repeat(1 << 20));
    let said = says(move |_, _| head.clone());
    is_broken(said.call(Op::Ids(Kind::Account, 0)).await, "broke off");
    // Nothing, or never the rest.
    for part in ["", "HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n{"] {
        let start = Instant::now();
        let said = says(move |_, _| part.into());
        is_broken(said.call(Op::Ids(Kind::Account, 0)).await, "no answer in");
        assert_eq!(start.elapsed().as_secs(), CALL_TIMEOUT.as_secs());
    }
}

/// A connection that is never made counts too.
#[tokio::test(start_paused = true)]
async fn connecting_is_part_of_the_time() {
    struct Never;
    impl Dial for Never {
        type Stream = DuplexStream;
        async fn dial(&self) -> Result<DuplexStream> {
            std::future::pending().await
        }
    }
    let client = Client::new(Never, SECRET);
    let said = client.call(Op::Ids(Kind::Domain, 0)).await;
    is_broken(said, "no answer in");
}

#[tokio::test]
async fn only_an_id_that_is_one_goes_into_a_request() {
    let long = "a".repeat(65);
    for id in ["", " ", "a b", "a\nb", "a\0", "é", &long] {
        let bad = json!({"ids": ["ok", id], "created": {"new": {"id": id}}});
        let client = says(move |m, _| result(m, bad.clone()));
        is_broken(client.accounts().await, "an id that is none");
        let made = client.create(Op::AddDomain("a.example")).await;
        is_broken(made, "without an id");
    }
    for ids in [json!(null), json!({"a": 1}), json!([1]), json!([null])] {
        let client = says(move |m, _| result(m, json!({ "ids": ids })));
        is_broken(client.domains().await, "id");
    }
}

#[tokio::test]
async fn pages_end() {
    // Always more.
    let client = says(|m, a| {
        let from = a["position"].as_u64().unwrap();
        let ids: Vec<String> = (from..from + 900).map(|n| format!("i{n}")).collect();
        result(m, json!({ "ids": ids }))
    });
    is_broken(client.accounts().await, "too many");
    // The same again and again: that was all.
    let client = says(|m, _| match m.ends_with("query") {
        true => result(m, json!({"ids": ["a", "b", "a"]})),
        false => result(m, json!({"list": []})),
    });
    assert!(client.accounts().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_answer_is_about_what_was_asked() {
    let client = says(|m, _| match m.ends_with("query") {
        true => result(m, json!({"ids": ["a"]})),
        false => result(m, json!({"list": [{"id": "b", "size": 1}]})),
    });
    is_broken(client.queued().await, "not asked for");
    let client = says(|_, _| result("x:Role/query", json!({"ids": []})));
    is_broken(client.domains().await, "not the answer");
    // Done, but to another one.
    let client = says(|m, _| result(m, json!({"updated": {"b": null}, "destroyed": ["b"]})));
    for op in [Op::RemoveAccount("a"), Op::PlainDomain("a")] {
        is_broken(client.change(op, "a").await, "not said to be done");
    }
    client.change(Op::RemoveAccount("b"), "b").await.unwrap();
}

/// Any shape of JSON in any place is an error of the call, never a panic.
#[tokio::test]
async fn an_answer_of_another_shape_is_an_error() {
    let shapes = [
        "null",
        "7",
        "\"a\"",
        "[]",
        "{}",
        "[[]]",
        "[{}]",
        "[7]",
        "[null, null]",
    ];
    for shape in shapes {
        let part: Value = serde_json::from_str(shape).unwrap();
        for whole in [
            part.clone(),
            json!({ "methodResponses": part }),
            json!({ "methodResponses": [part] }),
            json!({"methodResponses": [["x:Domain/query"]]}),
            json!({"methodResponses": [["x:Domain/query", part]]}),
            json!({"methodResponses": [["x:Domain/query", {"ids": {"a": part}}]]}),
        ] {
            let client = says(move |_, _| response(&whole.to_string()));
            is_broken(client.domains().await, "");
        }
        for list in [part.clone(), json!({ "list": {"a": part} })] {
            let client = says(move |m, _| match m.ends_with("query") {
                true => result(m, json!({"ids": ["a"]})),
                false => result(m, list.clone()),
            });
            is_broken(client.domains().await, "");
            is_broken(client.create(Op::AddDomain("a.example")).await, "");
            is_broken(client.change(Op::PlainDomain("a"), "a").await, "");
        }
    }
}

/// It knows the secret and could say it back wherever it says something (P0-MBX-7).
#[tokio::test]
async fn nothing_it_says_is_in_an_error() {
    let login = format!("host@jkbase.internal:{SECRET}");
    let basic = base64::engine::general_purpose::STANDARD.encode(login);
    for word in [SECRET.to_string(), basic, "a-word-of-its-own".into()] {
        let w = word.clone();
        let why = json!({"type": w, "description": w, "properties": [w, "quotas", {"property": w}],
            "validationErrors": [{"property": w, w.clone(): w}], w.clone(): w});
        let refusals = ["notCreated", "notUpdated", "notDestroyed"];
        let mut answers: Vec<String> = refusals
            .iter()
            .map(|r| json!({"methodResponses": [["x:Domain/set", {*r: {w.clone(): why}}]]}))
            .chain([
                json!({"methodResponses": [["error", why]]}),
                json!({"methodResponses": [[w, {}]]}),
                json!({w.clone(): w}),
                json!(w),
                json!({"methodResponses": [["x:Domain/set", {"created": {"new": {"id": why}}}]]}),
            ])
            .map(|a| response(&a.to_string()))
            .collect();
        answers.push(response(&word));
        answers.push(format!("HTTP/1.1 401 {word}\r\nx: {word}\r\n\r\n{word}"));
        answers.push(format!("{word}\r\n\r\n"));
        for answer in answers {
            let client = says(move |_, _| answer.clone());
            let e = client.create(Op::AddDomain("a.example")).await.unwrap_err();
            let said = format!("{e} {e:?}");
            assert!(!said.contains(&word), "{said}");
        }
        // In an object, where one of the host's types should be.
        for list in [
            json!([{"id": "a", "name": {w.clone(): w}}]),
            json!([{"id": w, "name": w}]),
            json!(w),
        ] {
            let client = says(move |m, _| match m.ends_with("query") {
                true => result(m, json!({"ids": ["a"]})),
                false => result(m, json!({ "list": list })),
            });
            let report = reconcile(&client, &[], |_| false).await;
            assert!(report.broken.is_some());
            let said = format!("{report:?}");
            assert!(!said.contains(&word), "{said}");
        }
    }
}

#[tokio::test]
async fn a_refusal_says_what_the_host_has_words_for() {
    let why = json!({"type": "invalidProperties", "properties": ["quotas", "x", "name"]});
    let client = says(move |m, _| result(m, json!({"notUpdated": {"a": why}})));
    let said = client.change(Op::PlainDomain("a"), "a").await.unwrap_err();
    let should = "refused: x:Domain/set: invalidProperties quotas name";
    assert_eq!(said.to_string(), should);
}

//! What a VM may answer, and what the host makes of it.

use crate::client::{CALL_TIMEOUT, Client, Dial, Error, MAX_ANSWER};
use crate::fake::{SECRET, request, response};
use crate::ops::{Kind, MAX_LISTED, Op};
use crate::reconcile::{Access, Wanted, reconcile};
use anyhow::Result;
use base64::Engine;
use jkbase_common::mailbox::{HOST_ACCOUNT, INTERNAL_DOMAIN};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncWriteExt, DuplexStream};
use tokio::time::Instant;

type Answer = dyn Fn(&str, &Value) -> String + Send + Sync;

/// Gives this answer, whatever it is, and then holds the line.
#[derive(Clone)]
pub(super) struct Says {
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

pub(super) fn says(
    answer: impl Fn(&str, &Value) -> String + Send + Sync + 'static,
) -> Client<Says> {
    Client::new(dial(answer), SECRET)
}

fn dial(answer: impl Fn(&str, &Value) -> String + Send + Sync + 'static) -> Says {
    Says {
        answer: Arc::new(answer),
        heard: Arc::default(),
    }
}

/// An orderly answer to the call, with this result.
pub(super) fn result(method: &str, result: Value) -> String {
    response(&json!({"methodResponses": [[method, result, "0"]]}).to_string())
}

pub(super) fn is_broken<T: std::fmt::Debug>(said: Result<T, Error>, why: &str) {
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

/// What a run holds at once, a VM can't choose.
#[tokio::test]
async fn objects_come_once_and_not_too_much_of_them() {
    let twice = says(|m, _| match m.ends_with("query") {
        true => result(m, json!({"ids": ["a"]})),
        false => {
            let one = json!({"id": "a", "size": 1});
            result(m, json!({"list": [one, one]}))
        }
    });
    is_broken(twice.queued().await, "not asked for");

    // Many, and each with a lot that nobody wants.
    let calls = Arc::new(Mutex::new(0));
    let large = |kind: &'static str, calls: Arc<Mutex<usize>>| {
        says(move |m, a| {
            if m.ends_with("query") {
                let ids = (0..900).map(|n| format!("i{n:04}"));
                return result(m, json!({"ids": ids.collect::<Vec<_>>()}));
            }
            assert!(m.starts_with(kind));
            *calls.lock().unwrap() += 1;
            let pad = "x".repeat(MAX_ANSWER / 60);
            let typed = json!({"@type": "Manual"});
            let object = |id: &Value| {
                json!({"id": id, "@type": "User", "name": pad, "domainId": "d", "size": 1,
                "dkimManagement": typed, "dnsManagement": typed, "certificateManagement": typed})
            };
            let list = a["ids"].as_array().unwrap().iter().map(object);
            result(m, json!({"list": list.collect::<Vec<_>>()}))
        })
    };
    let most = MAX_LISTED / (MAX_ANSWER / 60 * 50) + 1;
    is_broken(
        large("x:Account", calls.clone()).accounts().await,
        "too much",
    );
    is_broken(large("x:Domain", calls.clone()).domains().await, "too much");
    assert!(*calls.lock().unwrap() <= 2 * most);
    // A long queue counts for less.
    let queued = large("x:Queued", calls).queued().await.unwrap();
    assert!((50..900).contains(&queued.len()));
}

/// The most a VM can be asked about, in the time of a blink and not of a run: nothing in between
/// the calls gives way to anybody else.
#[tokio::test]
async fn many_accounts_and_domains_are_soon_looked_through() {
    let client = says(|m, a| {
        if m.contains("Queued") {
            return result(m, json!({"ids": []}));
        }
        if m.ends_with("query") {
            let ids = (0..1000).map(|n| format!("i{n:04}"));
            return result(m, json!({"ids": ids.collect::<Vec<_>>()}));
        }
        let typed = json!({"@type": "Manual"});
        let object = |id: &Value| {
            let n: usize = id.as_str().unwrap()[1..].parse().unwrap();
            let (name, domain) = match (m.contains("Domain"), n) {
                (true, 999) => (INTERNAL_DOMAIN.to_string(), ""),
                (false, 0) => (HOST_ACCOUNT.to_string(), "i0999"),
                _ => (format!("n{n}"), "i0998"),
            };
            json!({"id": id, "@type": "User", "name": name, "domainId": domain, "enable": true,
                "dkimManagement": typed, "dnsManagement": typed, "certificateManagement": typed})
        };
        let list = a["ids"].as_array().unwrap().iter().map(object);
        result(m, json!({"list": list.collect::<Vec<_>>()}))
    });
    // More than there can be, to tell slow from slow machine.
    let wanted: Vec<Wanted> = (0..1000)
        .map(|n| Wanted {
            id: format!("mb-{n:032x}"),
            address: format!("nobody{n}@n998"),
            aliases: Vec::new(),
            quota_bytes: 1,
            access: Access::Purge,
            account_id: None,
            deletion: 1,
            passwords: Vec::new(),
        })
        .collect();
    let begun = std::time::Instant::now();
    let report = reconcile(&client, &wanted, |_| None).await;
    // It said yes to nothing that was asked of it.
    assert!(report.broken.is_some() && report.gone.is_empty());
    assert!(begun.elapsed().as_secs() < 4, "{:?}", begun.elapsed());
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
            let report = reconcile(&client, &[], |_| None).await;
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

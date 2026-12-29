//! A server that does all it can: nothing of it makes an archive that looks whole, a path, a request
//! of its choice, or an export without an end.

use super::*;

/// What the VM says that must be nowhere: in no request, no path, no error.
const MARK: &str = "HOSTILE";

/// Three letters, and `twist` answers what it likes. The export must fail, and quote nothing.
async fn fails(
    what: &str,
    twist: impl FnMut(&str, &Value, &mut Mailbox) -> Option<Reply> + Send + 'static,
) -> ExportError {
    let vm = Vm::new(Mailbox::of(3), twist);
    let (done, bytes) = try_with(vm, LIMITS).await;
    let why = done.expect_err(what);
    assert!(!format!("{why} {why:?}").contains(MARK), "{what}: {why:?}");
    let asked = format!("{:?}", vm.asked.lock().unwrap());
    assert!(!asked.contains(MARK), "{what}: {asked}");
    assert!(
        !String::from_utf8_lossy(&bytes).contains(MARK),
        "{what}: in the archive"
    );
    why
}

fn broken_by(why: &ExportError, what: &str, words: &str) {
    assert!(
        matches!(why, ExportError::Server(Error::Broken(_))),
        "{what}: {why:?}"
    );
    assert!(why.to_string().contains(words), "{what}: {why}");
}

#[tokio::test(start_paused = true)]
async fn a_letter_of_a_wrong_length_ends_it() {
    // Each letter has 21 bytes.
    let text = b"Subject: letter 0\r\n\r\n";
    assert_eq!(text.len(), 21);
    let chunked = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".to_vec();
    let until_closed = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
    let another = "of another length";
    type Case = (&'static str, fn(Vec<u8>) -> Reply, Vec<u8>, &'static str);
    let cases: Vec<Case> = vec![
        (
            "less",
            Reply::Raw,
            [head(20), text[..20].into()].concat(),
            another,
        ),
        (
            "more",
            Reply::Raw,
            [head(22), text.into(), b"x".into()].concat(),
            another,
        ),
        (
            "no length",
            Reply::Raw,
            [until_closed, text.into()].concat(),
            another,
        ),
        ("without end", Reply::Endless, chunked, another),
        (
            "breaks off",
            Reply::Raw,
            [head(21), text[..9].into()].concat(),
            "broke off",
        ),
        ("nothing", Reply::Raw, Vec::new(), "broke off"),
        (
            "an error",
            Reply::Raw,
            b"HTTP/1.1 500 HOSTILE\r\ncontent-length: 0\r\n\r\n".into(),
            "HTTP 500",
        ),
        (
            "a part",
            Reply::Raw,
            b"HTTP/1.1 206 OK\r\ncontent-length: 21\r\n\r\n".into(),
            "HTTP 206",
        ),
    ];
    for (what, how, bytes, words) in cases {
        let why = fails(what, move |method, _, _| {
            (method == "download").then(|| how(bytes.clone()))
        });
        broken_by(&why.await, what, words);
    }
    // More than was announced is somebody else's: it isn't in the archive.
    let vm = Vm::new(Mailbox::of(1), move |method, _, _| {
        let more = [head(21), text.into(), MARK.into()].concat();
        (method == "download").then_some(Reply::Raw(more))
    });
    let (_, files) = whole(vm).await;
    assert_eq!(texts(&files), [text]);
}

#[tokio::test(start_paused = true)]
async fn a_server_that_stops_or_trickles_is_given_up() {
    for (method, bytes, words) in [
        ("Mailbox/query", vec![], "no answer"),
        ("Email/query", b"HTTP/1.1 200".to_vec(), "no answer"),
        ("Email/get", head(5000), "no answer"),
        ("download", vec![], "no answer about a letter"),
        (
            "download",
            [head(21), b"Sub".into()].concat(),
            "stopped coming",
        ),
    ] {
        let begun = tokio::time::Instant::now();
        let why = fails(method, move |asked, _, _| {
            (asked == method).then(|| Reply::Hang(bytes.clone()))
        });
        broken_by(&why.await, method, words);
        assert!(begun.elapsed() < 2 * STALL, "{method}");
    }
    // Never quite stopping, it has the whole time and no more.
    let begun = tokio::time::Instant::now();
    let why = fails("a trickle", |method, _, mailbox| {
        mailbox.letters[0].text = vec![b'x'; 1 << 20];
        let every = Duration::from_secs(20);
        (method == "download").then(|| Reply::Drip(head(1 << 20), every))
    });
    let why = why.await;
    assert!(matches!(why, ExportError::TimeUp), "{why:?}");
    assert!(begun.elapsed() < HOUR + STALL);
}

#[tokio::test(start_paused = true)]
async fn a_list_without_an_end_ends() {
    let page = |ids: Vec<String>| Some(Reply::Said(json!({ "ids": ids })));
    // The same page for ever doesn't count as the end.
    let why = fails("the same page", move |method, _, mailbox| {
        let ids = mailbox.letters.iter().map(|l| l.id.clone()).collect();
        if method == "Email/query" {
            page(ids)
        } else {
            None
        }
    });
    broken_by(&why.await, "the same page", "circles");
    // New ids for ever, of letters that aren't there.
    for each in [50, PAGE] {
        let mut n = 0;
        let why = fails("new ids", move |method, _, _| {
            n += each;
            let ids = (n..n + each).map(|n| format!("x{n}")).collect();
            if method == "Email/query" {
                page(ids)
            } else {
                None
            }
        });
        let why = why.await;
        assert!(
            matches!(why, ExportError::TooMuch("letters, events and contacts")),
            "{why:?}"
        );
    }
    let mut n = 0;
    let why = fails("new folders", move |method, _, _| {
        n += 1;
        let ids = (0..50).map(|i| format!("f{n}x{i}")).collect();
        if method == "Mailbox/query" {
            page(ids)
        } else {
            None
        }
    });
    let why = why.await;
    assert!(matches!(why, ExportError::TooMuch("folders")), "{why:?}");
    // Other folders at each listing, and a letter that is never there.
    let mut n = 0;
    let why = fails(
        "folders that change",
        move |method, asked, _| match method {
            "Mailbox/query" if asked["position"] == 0 => {
                n += 1;
                page((0..400).map(|i| format!("f{n}x{i}")).collect())
            }
            "Mailbox/query" => page(vec![]),
            "Mailbox/get" => {
                let list = asked["ids"].as_array().unwrap().iter();
                let list: Vec<_> = list.map(|id| json!({"id": id, "name": "f"})).collect();
                Some(Reply::Said(json!({ "list": list })))
            }
            _ => None,
        },
    );
    let why = why.await;
    assert!(matches!(why, ExportError::TooMuch("folders")), "{why:?}");
    // More on a page than was asked for.
    let why = fails("a long page", move |method, _, _| {
        let ids = (0..=PAGE).map(|n| format!("x{n}")).collect();
        if method == "Email/query" {
            page(ids)
        } else {
            None
        }
    });
    broken_by(&why.await, "a long page", "longer page");
    // An answer larger than any.
    let why = fails("a large answer", |method, _, _| {
        let chunked = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";
        (method == "Email/get").then(|| Reply::Endless(chunked.to_vec()))
    });
    broken_by(&why.await, "a large answer", "too large");
}

/// Ids, names and dates that would do something if they got anywhere.
#[tokio::test(start_paused = true)]
async fn what_it_names_goes_nowhere_unchecked() {
    let bad = [
        "",
        "../HOSTILE",
        "a/HOSTILE",
        "HOSTILE?x=1",
        "HOSTILE HTTP/1.1\r\nx: y",
        "HOSTILE%2f",
        "HOSTILE\0",
        "HOSTILEé",
    ];
    let long = MARK.repeat(1000);
    for id in bad.into_iter().chain([long.as_str()]) {
        for (method, words) in [
            ("Email/query", "a letter's id"),
            ("Mailbox/query", "a folder's id"),
        ] {
            let ids = json!({"ids": [id]});
            let why = fails(id, move |asked, _, _| {
                (asked == method).then(|| Reply::Said(ids.clone()))
            });
            broken_by(&why.await, id, words);
        }
        for field in ["blobId", "receivedAt"] {
            if (field, id) == ("receivedAt", "") {
                continue;
            }
            let mut letter = json!({"id": "e0", "blobId": "b", "size": 1,
                "mailboxIds": {}, "receivedAt": ""});
            letter[field] = id.into();
            let list = json!({"list": [letter]});
            let why = fails(id, move |asked, _, _| {
                (asked == "Email/get").then(|| Reply::Said(list.clone()))
            });
            broken_by(&why.await, id, "a letter not as expected");
        }
    }
    for field in ["name", "parentId", "role"] {
        let mut folder = json!({"id": "in", "name": "x"});
        folder[field] = long.as_str().into();
        let list = json!({"list": [folder]});
        let why = fails(field, move |asked, _, _| {
            (asked == "Mailbox/get").then(|| Reply::Said(list.clone()))
        });
        broken_by(&why.await, field, "a folder not as expected");
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_isnt_one_ends_it() {
    let letter = |id: &str, size: Value| json!({"id": id, "blobId": "b", "size": size, "mailboxIds": {}, "receivedAt": ""});
    for (what, method, answer, words) in [
        (
            "another letter",
            "Email/get",
            json!({"list": [letter("other", json!(1))]}),
            "something else",
        ),
        (
            "one twice",
            "Email/get",
            json!({"list": [letter("e0", json!(21)), letter("e0", json!(21))]}),
            "something else",
        ),
        (
            "a huge one",
            "Email/get",
            json!({"list": [letter("e0", json!(MAX_LETTER + 1))]}),
            "larger than any",
        ),
        (
            "a size below 0",
            "Email/get",
            json!({"list": [letter("e0", json!(-1))]}),
            "not as expected",
        ),
        (
            "a word for a size",
            "Email/get",
            json!({"list": [letter("e0", json!(MARK))]}),
            "not as expected",
        ),
        ("no list", "Email/get", json!({}), "no list"),
        ("no ids", "Email/query", json!({"ids": MARK}), "no ids"),
        ("no folders", "Mailbox/query", json!([]), "no ids"),
        (
            "another folder",
            "Mailbox/get",
            json!({"list": [{"id": "x", "name": "y"}]}),
            "something else",
        ),
    ] {
        let why = fails(what, move |asked, _, _| {
            (asked == method).then(|| Reply::Said(answer.clone()))
        });
        broken_by(&why.await, what, words);
    }
    // A refusal at the first page isn't a letter that has gone.
    for (method, why) in [
        ("Email/query", "anchorNotFound"),
        ("Email/query", MARK),
        ("Mailbox/get", "forbidden"),
    ] {
        let refused = fails(method, move |asked, _, _| {
            (asked == method).then(|| Reply::Said(json!({ "error": why })))
        });
        let refused = refused.await;
        assert!(
            matches!(refused, ExportError::Server(Error::Refused(_))),
            "{refused:?}"
        );
    }
}

/// The host's own table gives it, but it goes into a path all the same.
#[tokio::test(start_paused = true)]
async fn an_account_that_is_none_is_asked_nothing() {
    let vm = Vm::plain(Mailbox::of(1));
    for account in ["", "a/b", "a b"] {
        let reader = vm.reader_of(account);
        let done = export(&reader, LIMITS, &mut Kept::default()).await;
        assert!(done.is_err());
    }
    assert!(vm.asked.lock().unwrap().is_empty());
}

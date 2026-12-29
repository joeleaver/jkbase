use super::*;

const REFUSED: [Refuses; 4] = [
    Refuses::NoMemory,
    Refuses::TooMany,
    Refuses::TooLong,
    Refuses::TooLongUnsaid,
];

#[test]
fn a_page_too_large_is_asked_for_in_smaller_ones_whatever_says_so() {
    for refuses in REFUSED {
        for most in [1, 2] {
            let mut f = mailbox();
            (f.most, f.refuses) = (most, refuses);
            let mut r = run(f, UP);
            let looked = r.server.read_all(true).ok().unwrap();
            assert_eq!(looked.too_large, 0, "{refuses:?}");
            let fake = r.fake.lock().unwrap();
            let listed: HashSet<_> = fake.listed.iter().collect();
            assert_eq!((listed.len(), fake.listed.len()), (34, 34), "{refuses:?}");
        }
    }
}

/// An invitation anybody can send, say: the rest is looked at, and nothing is claimed of it.
#[test]
fn one_thing_too_large_by_itself_is_counted_and_the_rest_listed() {
    for refuses in REFUSED {
        for (kind, method) in [
            ("Mailbox", "Mailbox/get"),
            ("CalendarEvent", "CalendarEvent/get"),
            ("CalendarEventNotification", "CalendarEventNotification/get"),
            ("ContactCard", "ContactCard/get"),
            ("EmailSubmission", "EmailSubmission/get"),
        ] {
            let mut f = mailbox();
            f.refuses = refuses;
            f.large = vec![(method, "1")];
            let mut r = run(f, UP);
            let looked = r.server.read_all(true).ok().unwrap();
            // In each of two accounts.
            assert_eq!(looked.too_large, 2, "{refuses:?} {kind}");
            assert_eq!(r.fake.lock().unwrap().listed.len(), 32);
            let good = looked.told(&Log::Whole, WholeRead::made_up());
            assert!(!good.whole_store, "{kind}");
            assert!(good.what.contains("; 2 too large"), "{}", good.what);
        }
    }
}

#[test]
fn a_letter_file_or_script_too_large_by_itself_is_not_told() {
    for method in [
        "Email/get",
        "FileNode/get",
        "SieveScript/get",
        "x:QueuedMessage/get",
    ] {
        for refuses in REFUSED {
            let mut f = mailbox();
            (f.refuses, f.large) = (refuses, vec![(method, "0")]);
            let said = run(f, UP).read(true);
            assert_eq!(said, ("could not tell", TOO_LARGE.into()), "{method}");
        }
    }
}

#[test]
fn an_unavailable_server_whose_log_has_no_reason_is_not_told() {
    let mut f = mailbox();
    (f.most, f.refuses) = (1, Refuses::Fault);
    let mut r = run(f, UP);
    // That of an earlier page is no reason for this one.
    std::fs::write(&r.server.log, "(limit.memory-budget)").unwrap();
    assert!(r.server.had_no_memory().unwrap());
    let (verdict, why) = r.read(true);
    assert!(verdict == "could not tell" && why != TOO_LARGE, "{why}");
}

#[test]
fn what_is_too_large_to_list_or_comes_at_once_is_not_told() {
    let long = String::from_utf8(Refuses::TooLong.say(Path::new(""))).unwrap();
    for method in [
        "x:Account/query",
        "ContactCard/query",
        "Identity/get",
        "VacationResponse/get",
    ] {
        let mut f = mailbox();
        f.instead.insert(method, long.clone());
        let said = run(f, UP).read(true);
        assert_eq!(said, ("could not tell", TOO_LARGE.into()), "{method}");
    }
}

/// `n` things of one kind, of which a server gives `most` at once, and none of some, and of their
/// ids `most_ids(limit)`, or refuses. How many questions it got, and how many were too large.
fn asked_for(
    n: usize,
    most: usize,
    large: fn(usize) -> bool,
    most_ids: fn(usize) -> Option<usize>,
) -> (usize, usize) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut r = run(Fake::default(), UP);
    r.server.at = l.local_addr().unwrap();
    let asked = Arc::new(Mutex::new(0));
    let count = asked.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let v: Value = serde_json::from_slice(&request(&mut s).1).unwrap();
            let args = &v["methodCalls"][0][1];
            *count.lock().unwrap() += 1;
            let said = match args["ids"].as_array() {
                None => match most_ids(args["limit"].as_u64().unwrap() as usize) {
                    None => answered("error", json!({ "type": "requestTooLarge" })),
                    Some(given) => {
                        let from = args["position"].as_u64().unwrap() as usize;
                        let to = n.min(from + given);
                        let ids: Vec<_> = (from..to).map(|i| i.to_string()).collect();
                        answered("K/query", json!({ "ids": ids }))
                    }
                },
                Some(ids) => {
                    let is = |id: &Value| large(id.as_str().unwrap().parse().unwrap());
                    if ids.len() > most || ids.iter().any(is) {
                        answered("error", json!({ "type": "requestTooLarge" }))
                    } else {
                        let list: Vec<_> = ids.iter().map(|id| json!({ "id": id })).collect();
                        answered("K/get", json!({ "list": list }))
                    }
                }
            };
            let _ = s.write_all(said.as_bytes());
        }
    });
    let mut seen = 0;
    let look = &mut |_: &Value| {
        seen += 1;
        Ok(())
    };
    let listed = r.server.each("K", &json!({}), &["x"], LETTERS, look);
    let listed = listed.ok().unwrap();
    assert_eq!((seen + listed.too_large, listed.unheld), (n, 0));
    let asked = *asked.lock().unwrap();
    (asked, listed.too_large)
}

#[test]
fn whatever_a_server_refuses_there_is_an_end_to_the_questions() {
    let n = 1200;
    let all = |limit| Some(limit);
    // The ids, that there are no more, and three pages.
    assert_eq!(asked_for(n, 500, |_| false, all), (5, 0));
    // The rest with fewer, each a question or more.
    let few = 120;
    let ids: [fn(usize) -> Option<usize>; 5] = [
        all,
        |limit| (limit <= 70).then_some(limit),
        |limit| (limit <= 3).then_some(limit),
        |limit| (limit == 1).then_some(1),
        |_| Some(1),
    ];
    for most_ids in ids {
        for (most, large, too_large) in [
            (500, (|_| true) as fn(usize) -> bool, few),
            (500, |i| i % 2 == 0, few / 2),
            (500, |i| i == 70, 1),
            (1, |_| false, 0),
            (3, |_| false, 0),
            (13, |i| i % 10 == 9, few / 10),
        ] {
            let (asked, was) = asked_for(few, most, large, most_ids);
            assert_eq!(was, too_large);
            assert!(asked <= 4 * few + 22, "{asked}");
        }
    }
    // One large thing costs the way down to it and up again, no more.
    assert!(asked_for(n, 500, |i| i == 700, all).0 < 42);
    // Of ids, the way down is gone once.
    assert!(asked_for(few, 500, |_| false, |limit| (limit == 1).then_some(1)).0 <= 3 * few + 14);
}

/// Notices with the longest comments there can be, each byte of them six in JSON: 90 MiB in all.
#[test]
fn notices_of_the_largest_size_are_all_listed() {
    let n = 30;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut r = run(Fake::default(), UP);
    (r.server.at, r.server.most_said) = (l.local_addr().unwrap(), super::super::list::MOST_SAID);
    std::thread::spawn(move || {
        let comment = "\\u0001".repeat(512 << 10);
        for s in l.incoming() {
            let mut s = s.unwrap();
            let v: Value = serde_json::from_slice(&request(&mut s).1).unwrap();
            let args = &v["methodCalls"][0][1];
            let kind = "CalendarEventNotification";
            let said = match args["ids"].as_array() {
                None => {
                    let from = args["position"].as_u64().unwrap() as usize;
                    let ids: Vec<_> = (from..n).map(|i| i.to_string()).collect();
                    answered(&format!("{kind}/query"), json!({ "ids": ids }))
                }
                Some(ids) => {
                    assert_eq!(args["properties"], json!(["comment"]));
                    let one = |id| format!(r#"{{"id":{id},"comment":"{comment}"}}"#);
                    let list = ids.iter().map(one).collect::<Vec<_>>().join(",");
                    let body = format!(
                        r#"{{"methodResponses":[["{kind}/get",{{"list":[{list}]}},"0"]]}}"#
                    );
                    String::from_utf8(http(200, body.as_bytes())).unwrap()
                }
            };
            let _ = s.write_all(said.as_bytes());
        }
    });
    let (kind, asked, page) = DECODED[2];
    let mut seen = 0;
    let look = &mut |_: &Value| {
        seen += 1;
        Ok(())
    };
    let listed = r.server.each(kind, &json!({}), &[asked], page, look);
    let listed = listed.ok().unwrap();
    assert_eq!((seen, listed.unheld, listed.too_large), (n, 0, 0));
}

#[test]
fn an_answer_that_is_none_is_not_told() {
    for body in [
        "",
        "7",
        "{}",
        r#"{"methodResponses":[]}"#,
        r#"{"methodResponses":[["ContactCard/get"]]}"#,
    ] {
        let mut f = mailbox();
        let said = String::from_utf8(http(200, body.as_bytes())).unwrap();
        f.instead.insert("ContactCard/get", said);
        assert_eq!(run(f, UP).read(true).0, "could not tell", "{body}");
    }
}

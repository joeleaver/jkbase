//! Calendars and contacts: from a server that behaves, one where they change meanwhile, and one that
//! is hostile.

use super::dav_server::*;
use super::*;
use crate::export::dav::ITEMS_PAGE;

/// What the VM says that must be nowhere: in no request, no path, no error.
const MARK: &str = "HOSTILE";

/// Two calendars and an address book.
fn mailbox() -> Mailbox {
    let mut work = Group::of("work%20%C3%BC", 5);
    work.shown = Some("Wörk & <play>/..");
    let mut contacts = Group::of("default", 2);
    contacts.shown = None;
    Mailbox {
        calendars: vec![Group::of("default", 3), work],
        contacts: vec![contacts],
        ..Mailbox::of(1)
    }
}

/// What is in the archive below `top`, sorted.
fn under(files: &[(String, Vec<u8>)], top: &str) -> Vec<String> {
    let all = files.iter().filter(|(path, _)| path.starts_with(top));
    let mut out: Vec<_> = all
        .map(|(_, text)| String::from_utf8(text.clone()).unwrap())
        .collect();
    out.sort();
    out
}

fn there(groups: &[Group]) -> Vec<String> {
    let all = groups.iter().flat_map(|g| &g.items);
    let mut out: Vec<_> = all
        .map(|(.., text)| String::from_utf8(text.clone()).unwrap())
        .collect();
    out.sort();
    out
}

#[tokio::test(start_paused = true)]
async fn all_calendars_and_contacts_are_in_the_archive() {
    let mut mailbox = mailbox();
    mailbox.calendars[0].items[0].2 = Vec::new();
    mailbox.calendars[0].items[1].2 = vec![b'x'; 200_000];
    let vm = Vm::plain(mailbox.clone());
    let (counts, files) = whole(vm).await;
    let is = (counts.calendars, counts.events);
    assert_eq!((is, counts.address_books, counts.contacts), ((2, 8), 1, 2));
    assert_eq!(under(&files, "calendars/"), there(&mailbox.calendars));
    assert_eq!(under(&files, "contacts/"), there(&mailbox.contacts));
    let entry =
        |n: usize, dir: &str, name: &str| json!({"number": n, "directory": dir, "name": name});
    let calendars = json!([
        entry(1, "0001-default", "default"),
        entry(2, "0002-W_rk _ _play__", "Wörk & <play>/.."),
    ]);
    assert_eq!(parsed(&files, "calendars.json"), calendars);
    // Without a name of its own, it has the one in its path.
    let contacts = json!([entry(1, "0001-default", "default")]);
    assert_eq!(parsed(&files, "contacts.json"), contacts);
    let text = |path: &str| &files.iter().find(|(p, _)| p == path).expect(path).1;
    let second = text("calendars/0002-W_rk _ _play__/000000004.ics");
    assert_eq!(second, b"work%20%C3%BC 0\r\n");
    text("contacts/0001-default/000000002.vcf");
    let last = parsed(&files, &files.last().unwrap().0);
    assert_eq!(
        (&last["events"], &last["addressBooks"]),
        (&json!(8), &json!(1))
    );
    // Each was asked for once, and again it is the same.
    assert_eq!(vm.times("GET"), 10);
    assert_eq!(whole(vm).await.1, files);
}

#[tokio::test(start_paused = true)]
async fn pages_of_a_calendar_join_without_a_gap() {
    for events in [0, 1, ITEMS_PAGE - 1, ITEMS_PAGE, 2 * ITEMS_PAGE + 1] {
        let calendars = vec![Group::of("default", events)];
        let vm = Vm::plain(Mailbox {
            calendars: calendars.clone(),
            ..Mailbox::default()
        });
        let (counts, files) = whole(vm).await;
        assert_eq!(counts.events, events as u64);
        assert!(under(&files, "calendars/") == there(&calendars));
        assert_eq!(vm.times("GET"), events);
    }
}

/// `change` happens before the `at`th request by this method, once.
fn changes(
    method: &'static str,
    at: usize,
    change: impl Fn(&mut Mailbox) + Send + 'static,
) -> &'static Vm {
    let mut calls = 0;
    Vm::new(mailbox(), move |asked, _, mailbox| {
        calls += usize::from(asked == method);
        if asked == method && calls == at {
            change(mailbox);
        }
        None
    })
}

#[tokio::test(start_paused = true)]
async fn what_changes_meanwhile_isnt_left_out() {
    type Change = fn(&mut Mailbox);
    let cases: [(&str, &str, usize, Change); 7] = [
        ("one is deleted", "GET", 1, |m| {
            drop(m.calendars[0].items.remove(1))
        }),
        ("one is renamed", "GET", 1, |m| {
            m.calendars[0].items[1].1 = "new.x".into()
        }),
        ("one comes", "REPORT", 2, |m| {
            m.calendars[0]
                .items
                .push((9, "9.x".into(), b"came\r\n".into()));
        }),
        // From the second into the first, which was read.
        ("one is moved", "REPORT", 2, |m| {
            let moved = m.calendars[1].items.remove(0);
            m.calendars[0].items.push((9, "9.x".into(), moved.2));
        }),
        ("a calendar is deleted", "REPORT", 2, |m| {
            drop(m.calendars.pop())
        }),
        ("a calendar is renamed", "REPORT", 2, |m| {
            m.calendars[1].name = "renamed"
        }),
        ("a calendar comes", "GET", 8, |m| {
            m.calendars.push(Group::of("third", 2))
        }),
    ];
    for (what, method, at, change) in cases {
        let vm = changes(method, at, change);
        let (_, files) = whole(vm).await;
        let got = under(&files, "calendars/");
        let now = vm.mailbox.lock().unwrap().calendars.clone();
        for text in there(&now) {
            assert_eq!(
                got.iter().filter(|t| **t == text).count(),
                1,
                "{what}: {text}"
            );
        }
    }
}

/// Nothing but one event, and it goes from the calendar that is read last into the one that was
/// read: the first listing sees it nowhere.
#[tokio::test(start_paused = true)]
async fn the_only_event_isnt_lost_when_it_is_moved() {
    let mailbox = Mailbox {
        calendars: vec![Group::of("default", 0), Group::of("work", 1)],
        ..Mailbox::default()
    };
    let mut reports = 0;
    let vm = Vm::new(mailbox, move |asked, _, m| {
        reports += usize::from(asked == "REPORT");
        if asked == "REPORT" && reports == 2 {
            let moved = m.calendars[1].items.remove(0);
            m.calendars[0].items.push(moved);
        }
        None
    });
    let (counts, files) = whole(vm).await;
    assert_eq!(counts.events, 1);
    let now = vm.mailbox.lock().unwrap().calendars.clone();
    assert_eq!(under(&files, "calendars/"), there(&now));
}

/// One that is listed each time and never comes, and a calendar that is.
#[tokio::test(start_paused = true)]
async fn what_cant_be_read_is_not_left_out_silently() {
    for (method, missing) in [("GET", 8), ("REPORT", 2)] {
        let vm = Vm::new(mailbox(), move |asked, _, _| {
            (asked == method).then(|| status(404))
        });
        let (done, _) = try_with(vm, LIMITS).await;
        let unsettled = matches!(done, Err(ExportError::Unsettled(n)) if n == missing);
        assert!(unsettled, "{method}: {done:?}");
        assert_eq!(vm.times("PROPFIND"), LISTINGS as usize);
    }
    // As one that changes each time.
    let mut n = 100;
    let vm = Vm::new(mailbox(), move |asked, _, m| {
        if asked == "PROPFIND" {
            n += 1;
            m.calendars[0]
                .items
                .push((n, format!("{n}.x"), b"new".into()));
        }
        None
    });
    let (done, _) = try_with(vm, LIMITS).await;
    assert!(matches!(done, Err(ExportError::Unsettled(1))), "{done:?}");
}

#[tokio::test(start_paused = true)]
async fn letters_events_and_contacts_have_one_limit() {
    // One letter, eight events, two contacts.
    let vm = Vm::plain(mailbox());
    for letters in [11, 10] {
        let (done, _) = try_with(vm, Limits { letters, ..LIMITS }).await;
        assert_eq!(done.is_ok(), letters == 11, "{done:?}");
    }
}

/// The export must fail, ask for nothing the VM made up, and quote nothing.
async fn fails(
    what: &str,
    twist: impl FnMut(&str, &Value, &mut Mailbox) -> Option<Reply> + Send + 'static,
) -> ExportError {
    let vm = Vm::new(mailbox(), twist);
    let (done, bytes) = try_with(vm, LIMITS).await;
    let why = done.expect_err(what);
    assert!(!format!("{why} {why:?}").contains(MARK), "{what}: {why:?}");
    let asked = vm.asked.lock().unwrap();
    assert!(!format!("{asked:?}").contains(MARK), "{what}: {asked:?}");
    let bytes = String::from_utf8_lossy(&bytes);
    assert!(!bytes.contains(MARK), "{what}: in the archive");
    why
}

fn broken_by(why: &ExportError, what: &str, words: &str) {
    let broken = matches!(why, ExportError::Server(Error::Broken(_)));
    assert!(broken && why.to_string().contains(words), "{what}: {why:?}");
}

fn home() -> String {
    collection(HOME, None)
}

/// Another's collection beside the mailbox's own, as a server lists shared ones.
#[tokio::test(start_paused = true)]
async fn what_is_anothers_is_left_out_and_never_asked_for() {
    let vm = Vm::new(mailbox(), |method, path, _| {
        let own = collection(&format!("{HOME}default/"), Some("default"));
        let shared = collection("/dav/cal/bob%40example.com/HOSTILE/", Some(MARK));
        (method == "PROPFIND" && path == HOME).then(|| list(&(home() + &own + &shared)))
    });
    let (counts, files) = whole(vm).await;
    assert_eq!((counts.calendars, counts.events), (1, 3));
    assert!(!format!("{files:?}{:?}", vm.asked.lock().unwrap()).contains(MARK));
}

#[tokio::test(start_paused = true)]
async fn an_href_never_leads_away() {
    let calendars = |inside: String| {
        move |method: &str, path: &Value, _: &mut Mailbox| {
            (method == "PROPFIND" && path == HOME).then(|| list(&inside))
        }
    };
    let items = |inside: String| {
        move |method: &str, _: &Value, _: &mut Mailbox| (method == "REPORT").then(|| list(&inside))
    };
    for away in [
        "http://evil.example/HOSTILE",
        "//evil.example/HOSTILE",
        "/jmap/HOSTILE",
        "/dav/card/alice%40example.com/HOSTILE",
        "/dav/cal/alice%40example.com/..%2FHOSTILE",
        "/dav/cal/alice%40example.com/HOSTILE\nx: y",
        "/dav/cal/alice%40example.com/HOSTILE?x",
        "/dav/cal/alice%40example.com/a/b/HOSTILE",
        "",
    ] {
        let twist = calendars(home() + &collection(away, Some("x")));
        broken_by(&fails(away, twist).await, away, "no place of one");
        broken_by(
            &fails(away, items(thing(away))).await,
            away,
            "in a calendar",
        );
    }
    // Places that are ones, but not here.
    for other in [
        "/dav/cal/bob%40example.com/default/HOSTILE",
        "/dav/cal/alice%40example.com/other/HOSTILE",
        "/dav/cal/alice%40example.com/HOSTILE",
        HOME,
    ] {
        broken_by(
            &fails(other, items(thing(other))).await,
            other,
            "in a calendar",
        );
    }
    let own = format!("{HOME}default/");
    let inner = collection(&format!("{own}HOSTILE"), None);
    broken_by(
        &fails("one in another", items(inner)).await,
        "",
        "in a calendar",
    );
    for (what, inside, words) in [
        ("no home", collection(&own, None), "isn't the mailbox's"),
        ("nothing", String::new(), "isn't the mailbox's"),
        ("no collection", home() + &thing(&own), "not as expected"),
        (
            "an event",
            home() + &thing(&format!("{own}HOSTILE")),
            "not as expected",
        ),
        (
            "one it can't tell",
            home() + &only(&own, 500),
            "not as expected",
        ),
        (
            "a long name",
            home() + &collection(&own, Some(&MARK.repeat(200))),
            "too long",
        ),
    ] {
        broken_by(&fails(what, calendars(inside)).await, what, words);
    }
    let cut = home() + &collection(&own, None) + &only(HOME, 507);
    let why = fails("a part of them", calendars(cut)).await;
    assert!(matches!(why, ExportError::TooMuch("calendars")), "{why:?}");
}

#[tokio::test(start_paused = true)]
async fn a_calendar_without_an_end_ends() {
    let more = |path: &Value, items: String, next: &str| {
        let own = path["path"].as_str().unwrap();
        let next = if next.is_empty() {
            String::new()
        } else {
            token(next)
        };
        Some(list(&(items + &only(own, 507) + &next)))
    };
    let long = "x".repeat(1025);
    for next in ["", long.as_str()] {
        let next = next.to_string();
        let why = fails("no next page", move |method, asked, _| match method {
            "REPORT" => more(asked, thing(&format!("{HOME}default/0.x")), &next),
            _ => None,
        });
        broken_by(&why.await, "no next page", "without a next one");
    }
    let why = fails("the same page", move |method, asked, _| match method {
        "REPORT" => more(asked, thing(&format!("{HOME}default/0.x")), "x"),
        _ => None,
    });
    broken_by(&why.await, "the same page", "circles");
    // New ones for ever, which aren't there.
    let mut n = 0;
    let why = fails("new ones", move |method, asked, _| match method {
        "REPORT" => {
            let some = (n..n + 400).map(|n| thing(&format!("{HOME}default/x{n}")));
            n += 400;
            more(asked, some.collect(), "x")
        }
        _ => None,
    });
    let why = why.await;
    assert!(matches!(why, ExportError::TooMuch(_)), "{why:?}");
    // Other calendars at each listing.
    let mut n = 0;
    let why = fails("calendars that change", move |method, path, _| {
        if method == "GET" {
            return Some(status(404));
        }
        (method == "PROPFIND" && path == HOME).then(|| {
            n += 400;
            let some = (n..n + 400).map(|n| collection(&format!("{HOME}x{n}/"), None));
            list(&(home() + &some.collect::<String>()))
        })
    });
    let why = why.await;
    assert!(matches!(why, ExportError::TooMuch("calendars")), "{why:?}");
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_isnt_one_ends_it() {
    let chunked = b"HTTP/1.1 207 x\r\ntransfer-encoding: chunked\r\n\r\n";
    for method in ["PROPFIND", "REPORT"] {
        let begun = tokio::time::Instant::now();
        for (what, how, words) in [
            ("silence", Reply::Hang as fn(Vec<u8>) -> Reply, "in time"),
            ("no end", Reply::Endless, "too large"),
        ] {
            let bytes = if words == "in time" {
                vec![]
            } else {
                chunked.to_vec()
            };
            let why = fails(what, move |m, _, _| {
                (m == method).then(|| how(bytes.clone()))
            });
            broken_by(&why.await, what, words);
        }
        // It never stops, so its time is that of the whole answer.
        let why = fails("a trickle", move |m, _, _| {
            let head = b"HTTP/1.1 207 x\r\ncontent-length: 9999\r\n\r\n".to_vec();
            (m == method).then(|| Reply::Drip(head, Duration::from_secs(1)))
        });
        broken_by(&why.await, "a trickle", "in time");
        assert!(begun.elapsed() < 3 * STALL, "{method}");
        let dtd = "<!DOCTYPE HOSTILE>";
        for (what, answer) in [("a DTD", dtd), ("a part", "<D:response>")] {
            let why = fails(what, move |m, _, _| (m == method).then(|| list(answer)));
            broken_by(&why.await, what, "a list that isn't one");
        }
        let why = fails("another status", move |m, _, _| {
            (m == method).then(|| status(200))
        });
        broken_by(&why.await, "another status", "HTTP 200");
    }
    // What a mail layer says whose passwords can't do it.
    for method in ["PROPFIND", "REPORT", "GET"] {
        let why = fails(method, move |m, _, _| (m == method).then(|| status(403))).await;
        let refused = matches!(why, ExportError::Server(Error::Refused(_)));
        assert!(refused, "{method}: {why:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_event_that_isnt_whole_ends_it() {
    let raw = |bytes: &[u8]| bytes.to_vec();
    let huge = head(MAX_LETTER as usize + 1);
    for (what, how, bytes, words) in [
        (
            "breaks off",
            Reply::Raw as fn(Vec<u8>) -> Reply,
            [head(21), raw(b"BEGIN")].concat(),
            "broke off",
        ),
        (
            "stops",
            Reply::Hang,
            [head(21), raw(b"BEGIN")].concat(),
            "stopped coming",
        ),
        ("silence", Reply::Hang, vec![], "no answer about an event"),
        (
            "no length",
            Reply::Raw,
            raw(b"HTTP/1.1 200 OK\r\n\r\nBEGIN"),
            "without a length",
        ),
        ("a huge one", Reply::Raw, huge, "too large"),
        (
            "a part",
            Reply::Raw,
            raw(b"HTTP/1.1 206 OK\r\ncontent-length: 1\r\n\r\nx"),
            "HTTP 206",
        ),
    ] {
        let why = fails(what, move |method, _, _| {
            (method == "GET").then(|| how(bytes.clone()))
        });
        broken_by(&why.await, what, words);
    }
}

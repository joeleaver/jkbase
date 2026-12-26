//! `multistatus` answers, those of Stalwart and those that are none.

use super::*;

fn list(inside: &str) -> String {
    format!("<D:multistatus xmlns:D=\"DAV:\">{inside}</D:multistatus>")
}

const HREF: &str = "<D:href>/a</D:href>";
const FINE: &str = "<D:status>HTTP/1.1 200 OK</D:status>";

#[test]
fn what_a_server_says_is_understood() {
    let answer = "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
        <multistatus xmlns=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><!-- x -->\n\
        <response><href> /a/ </href><propstat><prop><resourcetype><collection/><C:calendar/>\
        </resourcetype><displayname>a &lt;b&gt; &#252;&#x1F600;<![CDATA[<&c>]]></displayname>\
        <C:displayname>no</C:displayname></prop><status>HTTP/1.1 200 OK</status></propstat>\
        <propstat><prop><getetag/></prop><status>HTTP/1.1 404 Not Found</status></propstat>\
        </response>\
        <x:response xmlns:x=\"DAV:\"><x:href>/b?a=1&amp;b</x:href><x:propstat><x:prop><x:resourcetype/>\
        </x:prop><x:status>HTTP/1.1 200 OK</x:status></x:propstat></x:response>\
        <response><href>/c</href><href>/d</href><status>HTTP/1.1 507 Insufficient Storage</status>\
        <error><number-of-matches-within-limits/></error></response>\
        <sync-token>urn:x&amp;1</sync-token></multistatus>\n";
    let entry = |href: &str, status| Entry {
        href: href.into(),
        status,
        ..Entry::default()
    };
    let expected = Multistatus {
        entries: vec![
            Entry {
                collection: true,
                name: Some("a <b> ü😀<&c>".into()),
                ..entry("/a/", None)
            },
            entry("/b?a=1&b", None),
            entry("/c", Some(507)),
            entry("/d", Some(507)),
        ],
        token: Some("urn:x&1".into()),
    };
    assert_eq!(parse(answer.as_bytes()).unwrap(), expected);
    assert_eq!(parse(list("").as_bytes()).unwrap(), Multistatus::default());
}

#[test]
fn what_is_none_is_an_error() {
    let props = |status: &str| {
        list(&format!(
            "<D:response>{HREF}<D:propstat><D:prop><D:resourcetype/></D:prop>{status}</D:propstat>\
             </D:response>"
        ))
    };
    assert!(parse(props(FINE).as_bytes()).is_ok());
    let deep = |n: usize| list(&("<x>".repeat(n) + &"</x>".repeat(n)));
    assert!(parse(deep(MAX_DEPTH - 1).as_bytes()).is_ok());
    let declared = |n: usize| {
        let all: String = (0..n).map(|n| format!(" xmlns:x{n}=\"u\"")).collect();
        list(&format!("<x{all}/>"))
    };
    assert!(parse(declared(MAX_DECLARATIONS - 1).as_bytes()).is_ok());
    let fine = props(FINE);
    for (what, answer) in [
        ("nothing", String::new()),
        ("no XML", "HOSTILE".into()),
        ("words before", format!("HOSTILE{fine}")),
        ("words behind", format!("{fine}HOSTILE")),
        ("two", format!("{fine}{fine}")),
        ("another root", "<D:prop xmlns:D=\"DAV:\"/>".into()),
        ("no namespace", "<multistatus/>".into()),
        ("another namespace", "<multistatus xmlns=\"DAV\"/>".into()),
        ("an unknown prefix", "<D:multistatus/>".into()),
        ("a part", fine[..fine.len() - 20].into()),
        ("only its start", "<D:multistatus xmlns:D=\"DAV:\">".into()),
        ("a wrong end", list("<x></y>")),
        ("too deep", deep(MAX_DEPTH)),
        ("many declarations", declared(MAX_DECLARATIONS)),
        ("a DTD", format!("<!DOCTYPE x>{fine}")),
        (
            "an entity of its own",
            format!(
                "<!DOCTYPE x [<!ENTITY x \"y\">]>{}",
                list("<D:sync-token>&x;</D:sync-token>")
            ),
        ),
        (
            "an unknown entity",
            list("<D:sync-token>&nbsp;</D:sync-token>"),
        ),
        ("no character", list("<D:sync-token>&#0;</D:sync-token>")),
        ("a program's own", format!("<?php HOSTILE?>{fine}")),
        (
            "an element in an href",
            list("<D:response><D:href>/a<x/></D:href></D:response>"),
        ),
        ("no href", list(&format!("<D:response>{FINE}</D:response>"))),
        (
            "neither status nor properties",
            list(&format!("<D:response>{HREF}</D:response>")),
        ),
        ("properties without a status", props("")),
        (
            "properties it can't tell",
            props("<D:status>HTTP/1.1 500 x</D:status>"),
        ),
        ("no number", props("<D:status>HTTP/1.1 HOSTILE</D:status>")),
        ("only a number", props("<D:status>200</D:status>")),
        (
            "properties of two",
            list(&format!(
                "<D:response>{HREF}{HREF}<D:propstat><D:prop/>{FINE}</D:propstat></D:response>"
            )),
        ),
        (
            "both",
            list(&format!(
                "<D:response>{HREF}{FINE}<D:propstat><D:prop/>{FINE}</D:propstat></D:response>"
            )),
        ),
    ] {
        let why = parse(answer.as_bytes()).expect_err(what);
        assert!(!format!("{why:?}").contains("HOSTILE"), "{what}: {why:?}");
    }
    assert!(parse(b"<multistatus xmlns=\"DAV:\">\xff</multistatus>").is_err());
}

/// As much of the worst as an answer may have: it takes no time to speak of, and no stack.
#[test]
fn the_worst_answers_are_done_with_at_once() {
    let most = crate::client::MAX_ANSWER;
    let filled = |piece: &dyn Fn(usize) -> String| {
        let mut all = String::new();
        for n in 0.. {
            if all.len() > most {
                break;
            }
            all += &piece(n);
        }
        all
    };
    let declared: String = (1..MAX_DECLARATIONS)
        .map(|n| format!(" xmlns:x{n}=\"u\""))
        .collect();
    let looked_up = format!("<x{declared}>") + &filled(&|_| "<D:a/>".into());
    let begun = std::time::Instant::now();
    for (what, inside) in [
        ("deep", filled(&|_| "<x>".into())),
        (
            "attributes",
            format!("<x{}/>", filled(&|n| format!(" a{n}=\"\""))),
        ),
        (
            "declarations",
            format!("<x{}/>", filled(&|n| format!(" xmlns:a{n}=\"u\""))),
        ),
        ("names to look up", looked_up),
    ] {
        let _ = parse(list(&inside).as_bytes());
        println!("{what}: {:?}", begun.elapsed());
    }
    // Hundreds of times what it takes.
    assert!(begun.elapsed().as_secs() < 60);
}

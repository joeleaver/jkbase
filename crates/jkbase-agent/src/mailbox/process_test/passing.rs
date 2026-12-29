//! What a mailbox sends that isn't stored as it is: letters by submission, and the bodies of requests
//! about calendars. However many come in at once and however slowly, they take little memory and keep
//! nobody else out (docs/mail-vm.md).

use super::downloads::{bob, others_go_on};
use super::harness::*;
use super::memory::{Text, Watch, keeps_to_it, letter, room};
use super::uploads::{nameless, none_nameless, these_wait};
use base64::Engine;
use jkbase_common::mailbox::HTTP_PORT;
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::task::JoinSet;

pub const XML: &str = "Depth: 1\r\nContent-Type: application/xml\r\n";
const ICAL: &str = "Content-Type: text/calendar\r\n";
/// The most a request may have (images/stalwart/settings.json).
pub const MOST: usize = 1024 * 1024;
const LARGE: usize = 24_000_000;

pub async fn mailboxes(mail: &Mail, name: &str, many: usize) -> Vec<Mailbox> {
    let mut users = Vec::new();
    for n in 0..many {
        let name = format!("{name}{n}");
        users.push(mail.make_mailbox(&name, "customer.example").await);
        room(mail, &users[n]).await;
    }
    users
}

pub fn home(user: &Mailbox) -> String {
    format!("/dav/cal/{}/default", user.login().0.replace('@', "%40"))
}

pub fn dav(user: &Mailbox, method: &str, file: &str, more: &str, body: &str) -> String {
    let (name, password) = user.login();
    let login = base64::engine::general_purpose::STANDARD.encode(format!("{name}:{password}"));
    format!(
        "{method} {}/{file} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
         Authorization: Basic {login}\r\n{more}Content-Length: {}\r\n\r\n{body}",
        home(user),
        body.len()
    )
}

/// The status, and all that comes until the connection ends. Reads no more than `pace` bytes, if
/// that isn't 0, every 10 ms.
pub async fn said(c: &mut Line, pace: usize) -> (String, String) {
    let status = c.line().await;
    let (mut got, mut free) = (Vec::new(), 0);
    loop {
        let more = c.read_some().await;
        if more.is_empty() {
            return (status, String::from_utf8_lossy(&got).into_owned());
        }
        free += more.len();
        got.extend(more);
        while pace > 0 && free >= pace {
            free -= pace;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

async fn ask(request: &str) -> (String, String) {
    let mut c = Line::open(CLIENT, HTTP_PORT).await;
    c.send_bytes(request.as_bytes()).await;
    said(&mut c, 0).await
}

fn event(uid: usize, size: usize) -> String {
    let line = "COMMENT:some words of no use at all\r\n";
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:big{uid}\r\n\
         DTSTAMP:20260101T000000Z\r\nDTSTART:20260101T000000Z\r\nSUMMARY:big\r\n{}\
         END:VEVENT\r\nEND:VCALENDAR\r\n",
        line.repeat(size / line.len())
    )
}

pub async fn put(user: &Mailbox, events: usize, size: usize) {
    for n in 0..events {
        let request = dav(user, "PUT", &format!("{n}.ics"), ICAL, &event(n, size));
        let (status, _) = ask(&request).await;
        assert!(status.contains(" 201 "), "{status}");
    }
}

/// As many requests as the host lets through, each of the largest size and all but its last byte.
pub async fn bodies_that_come_slowly_keep_to_the_memory(mail: &Mail) {
    let users = mailboxes(mail, "body", 32).await;
    let bob = bob(mail).await;
    let body = format!("<?xml version=\"1.0\"?><!--{}", "x".repeat(MOST - 25));
    assert_eq!(body.len(), MOST);
    let watch = Watch::new(mail);
    let mut open = Vec::new();
    for user in users.iter().cycle().take(127) {
        let mut c = Line::open(CLIENT, HTTP_PORT).await;
        let request = dav(user, "PROPFIND", "", XML, &body);
        c.send_bytes(&request.as_bytes()[..request.len() - 1]).await;
        open.push(c);
    }
    while nameless(mail) < open.len() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    others_go_on(&bob, "request bodies").await;
    // 127 of them in memory would be 127 MiB.
    let (_, now) = watch.most();
    println!("{} bodies wait, now {now} MiB", open.len());
    keeps_to_it(&watch, "request bodies");
    for c in &mut open {
        c.send_bytes(b"x").await;
    }
    for c in &mut open {
        let (status, _) = said(c, 0).await;
        assert!(status.contains(" 400 "), "{status}");
    }
    keeps_to_it(&watch, "request bodies, whole");
    none_nameless(mail).await;

    let (status, _) = ask(&dav(&users[0], "PROPFIND", "", XML, &format!("{body}x"))).await;
    assert!(status.contains(" 413 "), "{status}");
    // One that asks for very much of each event gets nothing.
    put(&users[0], 60, 100).await;
    let names = |many: usize, len: usize| -> String {
        (0..many).map(|n| format!("<p{n:0len$}/>")).collect()
    };
    for (asked, code) in [(names(90_000, 1), " 403 "), (names(1000, 900), " 507 ")] {
        let many = format!(
            "<D:propfind xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
             <D:prop>{asked}</D:prop></D:propfind>"
        );
        assert!(many.len() < MOST);
        let (status, _) = ask(&dav(&users[0], "PROPFIND", "", XML, &many)).await;
        assert!(status.contains(code), "{status}");
    }
    keeps_to_it(&watch, "very many properties");
}

/// Letters that never end over many connections keep neither mail from outside nor the letters of
/// others from coming in; and many large ones at once are all taken.
pub async fn submissions_keep_nobody_out(mail: &Mail) {
    let users = mailboxes(mail, "sender", 8).await;
    let bob = bob(mail).await;
    let watch = Watch::new(mail);
    let mut open = JoinSet::new();
    for user in users.iter().cycle().take(80) {
        let (user, to) = (user.clone(), bob.address.clone());
        open.spawn(async move {
            let mut c = begun(&user, &to).await;
            let text = own_letter(&user, 1, 8_000_000);
            c.send_bytes(text.as_bytes()).await;
            c
        });
    }
    let mut open = open.join_all().await;
    // One that is refused is told so only at its end, which never comes, but its file goes.
    these_wait(mail, open.len()).await;
    others_go_on(&bob, "submissions that don't end").await;
    let mut c = begun(&bob, &bob.address).await;
    let small = own_letter(&bob, 2, 1000);
    let said = c.smtp(&format!("{small}\r\n.")).await;
    assert!(said.starts_with("250"), "{said}");
    keeps_to_it(&watch, "submissions that don't end");
    let files = nameless(mail);
    assert!(files >= open.len(), "{files} files");
    for c in &mut open {
        assert!(c.is_silent().await, "refused: {}", c.line().await);
    }
    drop(open);
    ends_come_in_pieces(&bob).await;
    none_nameless(mail).await;

    let mut sent = JoinSet::new();
    for (n, user) in users.iter().cycle().take(16).cloned().enumerate() {
        let to = bob.address.clone();
        sent.spawn(async move {
            let mut c = begun(&user, &to).await;
            c.send_bytes(own_letter(&user, n, LARGE).as_bytes()).await;
            let said = c.smtp("\r\n.").await;
            assert!(said.starts_with("250"), "{said}");
        });
    }
    sent.join_all().await;
    keeps_to_it(&watch, "16 of 24 MB sent");
    others_go_on(&bob, "while they are delivered").await;
    let mut c = Line::imap_as(&bob).await;
    // What comes from outside may be taken for junk.
    let expected = 1 + 2 * 2 + 1 + ENDS + 16;
    let begun = std::time::Instant::now();
    loop {
        let mut there = 0;
        for folder in ["INBOX", "\"Junk Mail\""] {
            let said = c.imap(&format!("STATUS {folder} (MESSAGES)")).await;
            let count = said.split("MESSAGES ").nth(1).expect("a count");
            let digits = count.split(|c: char| !c.is_ascii_digit()).next();
            there += digits.unwrap().parse::<usize>().unwrap();
        }
        if there == expected {
            break;
        }
        assert!(
            begun.elapsed() < Duration::from_secs(120),
            "{there} of {expected} came"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    keeps_to_it(&watch, "and delivered");
}

const ENDS: usize = 4;
/// The server puts a letter away whenever 32 KiB of it are there, so also after eight or nine of
/// these, whichever it takes: with the last of so many, which is where the end is split.
const PIECE: usize = 4096;
const PIECES: usize = 72;

/// The end of a letter is one, wherever the network splits it.
async fn ends_come_in_pieces(user: &Mailbox) {
    for at in 1..=ENDS {
        let mut c = begun(user, &user.address).await;
        let (first, rest) = "\r\n.\r\n".split_at(at);
        let mut text = own_letter(user, 100 + at, 300_000);
        text.truncate(PIECES * PIECE - at);
        text.truncate(text.trim_end().len());
        text.push_str(&"x".repeat(PIECES * PIECE - at - text.len()));
        for piece in format!("{text}{first}").as_bytes().chunks(PIECE) {
            c.send_bytes(piece).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        c.send_bytes(rest.as_bytes()).await;
        let said = c.smtp_answer().await;
        assert!(said.starts_with("250"), "split at {at}: {said}");
    }
}

pub fn own_letter(user: &Mailbox, n: usize, size: usize) -> String {
    letter(Text::Ordinary, n, size).replacen("a@elsewhere.example", &user.address, 1)
}

/// A submission to which the server has said that the letter may come.
pub async fn begun(user: &Mailbox, to: &str) -> Line {
    let mut c = Line::submission_as(user).await;
    for (command, code) in [
        (format!("MAIL FROM:<{}>", user.address), "250"),
        (format!("RCPT TO:<{to}>"), "250"),
        ("DATA".into(), "354"),
    ] {
        let said = c.smtp(&command).await;
        assert!(said.starts_with(code), "{command}: {said}");
    }
    c
}

/// Somebody with a slow connection and a large calendar gets all of it, while others hold all the
/// room for answers: if not at once, then by asking for what is missing. Whether anybody is cut
/// depends on the pace of the machine, so this shows that they get through, not why. The server's
/// own unit tests show that an answer that keeps to its share isn't cut.
pub async fn a_slow_reader_gets_a_large_calendar(mail: &mut Mail) {
    const EVENTS: usize = 45;
    let users = mailboxes(mail, "cal", 5).await;
    for user in &users {
        put(user, EVENTS, 430_000).await;
    }
    mail.stop().await;
    mail.serve().await;
    let report = |user: &Mailbox, events: &BTreeSet<usize>| {
        let hrefs: String = events
            .iter()
            .map(|n| format!("<D:href>{}/{n}.ics</D:href>", home(user)))
            .collect();
        let body = format!(
            "<C:calendar-multiget xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
             <D:prop><C:calendar-data/></D:prop>{hrefs}</C:calendar-multiget>"
        );
        dav(user, "REPORT", "", XML, &body)
    };
    let all: BTreeSet<usize> = (0..EVENTS).collect();
    let (ann, others) = users.split_first().unwrap();
    let watch = Watch::new(mail);
    let (mut left, mut tries, mut cut) = (all.clone(), 0, 0);
    let mut open = Vec::new();
    while !left.is_empty() {
        tries += 1;
        assert!(tries <= 12, "{} events are missing", left.len());
        let mut c = Line::open(CLIENT, HTTP_PORT).await;
        c.send_bytes(report(ann, &left).as_bytes()).await;
        // The first time they come once hers is made, and then they are there already.
        let reads = tokio::spawn(async move { said(&mut c, 20_000).await.1 });
        tokio::time::sleep(Duration::from_secs(1)).await;
        for user in others {
            let mut c = Line::open(CLIENT, HTTP_PORT).await;
            c.send_bytes(report(user, &all).as_bytes()).await;
            open.push(c);
        }
        let got = reads.await.unwrap();
        if got.contains("</D:multistatus>") {
            left.retain(|n| !got.contains(&format!("UID:big{n}\r")));
        } else {
            cut += 1;
        }
        println!("try {tries}: {} events are missing", left.len());
    }
    println!("all after {tries} tries, of which {cut} were cut");
    keeps_to_it(&watch, "a slow reader among others");
}

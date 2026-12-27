//! Answers that clients don't read, or read slowly: what they take in memory, and that nobody who
//! asks for them keeps others from their letters (docs/mail-vm.md).

use super::delivery;
use super::harness::*;
use super::memory::{Load, Text, Watch, keeps_to_it, letter, room};
use base64::Engine;
use jkbase_common::mailbox::HTTP_PORT;
use jkbase_mail_admin::Delivery;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::task::JoinSet;

/// The attackers' mailboxes, and what is in them.
pub struct Bait {
    users: Vec<Mailbox>,
}

/// A letter of `size` bytes whose one part is base64, with `more` in its header.
fn packed(n: usize, size: usize, more: &str) -> String {
    let text = letter(Text::Noise, n, size);
    let body = text.split_once("\r\n\r\n").unwrap().1;
    let body: String = body
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<Vec<_>>()
        .chunks(76)
        .flat_map(|line| line.iter().chain(&['\r', '\n']))
        .collect();
    format!(
        "From: a@elsewhere.example\r\nSubject: packed\r\n{more}MIME-Version: 1.0\r\n\
         Content-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n\r\n{body}"
    )
}

async fn store(user: &Mailbox, folder: &str, text: &str) {
    let mut c = Line::imap_as(user).await;
    let said = c
        .imap(&format!("APPEND {folder} {{{}+}}\r\n{text}", text.len()))
        .await;
    assert!(said.contains("a1 OK"), "{said}");
}

impl Bait {
    pub async fn new(mail: &Mail) -> Self {
        let mut users = Vec::new();
        for n in 0..8 {
            let user = mail
                .make_mailbox(&format!("eve{n}"), "customer.example")
                .await;
            room(mail, &user).await;
            let mut c = Line::imap_as(&user).await;
            for folder in ["large", "wide", "small", "many", "mixed"] {
                assert!(c.imap(&format!("CREATE {folder}")).await.contains("a1 OK"));
            }
            store(&user, "large", &packed(n, 24_000_000, "")).await;
            let wide = format!("X-Wide: {}\r\n", "wide ".repeat(12_000));
            for k in 0..60 {
                store(&user, "wide", &packed(k, 2_000, &wide)).await;
            }
            for k in 0..28 {
                store(&user, "mixed", &packed(k, 2_000, &wide)).await;
            }
            store(&user, "mixed", &packed(n, 24_000_000, "")).await;
            for k in 0..12 {
                store(&user, "small", &packed(k, 900_000, "")).await;
            }
            let tiny = "Subject: x\r\n\r\nx\r\n";
            for _ in 0..40 {
                let many = format!(" {{{}+}}\r\n{tiny}", tiny.len()).repeat(300);
                let said = c.imap(&format!("APPEND many{many}")).await;
                assert!(said.contains("a1 OK"), "{said}");
            }
            users.push(user);
        }
        Self { users }
    }

    /// `each` connections of every mailbox that ask, and take nothing of the answer.
    pub async fn taken(&self, each: usize, folder: &str, ask: &str, compressed: bool) -> Vec<Line> {
        let mut open = JoinSet::new();
        for user in &self.users {
            let (user, ask) = (user.clone(), format!("{ask}\r\n"));
            let select = format!("SELECT {folder}");
            let mut c = Line::imap_as(&user).await;
            let said = c.imap(&select).await;
            let validity = said.split_once("UIDVALIDITY ").unwrap().1;
            let ask = ask.replace("{V}", validity.split_once(']').unwrap().0);
            open.spawn(async move {
                let mut all = Vec::new();
                for _ in 0..each {
                    let mut c = Line::imap_as(&user).await;
                    assert!(c.imap(&select).await.contains("a1 OK"));
                    if compressed {
                        assert!(c.imap("COMPRESS DEFLATE").await.contains("a1 OK"));
                    }
                    c.send_bytes(&packet(&ask, compressed)).await;
                    all.push(c);
                }
                all
            });
        }
        let open = open.join_all().await.into_iter().flatten().collect();
        // Until each has had its turn.
        let is_large = matches!(folder, "large" | "mixed");
        tokio::time::sleep(Duration::from_secs(if is_large { 60 } else { 8 })).await;
        open
    }
}

/// What a client sends to say `text`, as its first words after COMPRESS if that is on.
fn packet(text: &str, compressed: bool) -> Vec<u8> {
    if !compressed {
        return text.into();
    }
    let mut out = Vec::with_capacity(text.len() + 1024);
    flate2::Compress::new(flate2::Compression::fast(), false)
        .compress_vec(text.as_bytes(), &mut out, flate2::FlushCompress::Sync)
        .unwrap();
    out
}

/// What `c` gets for `ask`, whose tag is `z`, up to its end or the connection's. After each
/// 128 KB it takes nothing for a while, `pauses` times, so that the server's socket is full.
async fn answer(c: &mut Line, ask: &str, compressed: bool, mut pauses: usize) -> Vec<u8> {
    if compressed {
        assert!(c.imap("COMPRESS DEFLATE").await.contains("a1 OK"));
    }
    c.send_bytes(&packet(&format!("{ask}\r\n"), compressed))
        .await;
    let mut inflate = flate2::Decompress::new(false);
    let mut plain = vec![0; 64 * 1024];
    let (mut all, mut paused_at) = (Vec::new(), 0);
    loop {
        let came = c.read_some().await;
        if came.is_empty() {
            return all;
        }
        if compressed {
            let end = inflate.total_in() + came.len() as u64;
            let mut rest = &came[..];
            loop {
                let (taken, made) = (inflate.total_in(), inflate.total_out());
                inflate
                    .decompress(rest, &mut plain, flate2::FlushDecompress::Sync)
                    .unwrap();
                rest = &rest[(inflate.total_in() - taken) as usize..];
                let made = (inflate.total_out() - made) as usize;
                all.extend(&plain[..made]);
                if inflate.total_in() == end && made < plain.len() {
                    break;
                }
            }
        } else {
            all.extend(came);
        }
        let last = &all[all.len().saturating_sub(200)..];
        if String::from_utf8_lossy(last).contains("\r\nz OK") || all.starts_with(b"z ") {
            return all;
        }
        if pauses > 0 && all.len() >= paused_at + 128 * 1024 {
            pauses -= 1;
            paused_at = all.len();
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
}

/// Bob, with one letter of 5 MB.
pub async fn bob(mail: &Mail) -> Mailbox {
    let bob = mail.make_mailbox("bob", "customer.example").await;
    room(mail, &bob).await;
    store(&bob, "INBOX", &packed(77, 5_000_000, "")).await;
    bob
}

/// Bob gets the letter and leaves another, and mail comes in, all in good time.
pub async fn others_go_on(bob: &Mailbox, what: &str) {
    let begun = Instant::now();
    let mut c = Line::imap_as(bob).await;
    c.imap("SELECT INBOX").await;
    let got = answer(&mut c, "z FETCH 1 BODY.PEEK[]", false, 0).await;
    let text = packed(77, 5_000_000, "");
    assert!(contains(&got, text.as_bytes()), "{what}: {}", got.len());
    let got = begun.elapsed();
    store(bob, "INBOX", &packed(5, 2_000_000, "")).await;
    let said = delivery::send(
        "a@elsewhere.example",
        &bob.address,
        "Subject: x\r\n\r\nx\r\n",
    )
    .await;
    assert_eq!(said, Delivery::Stored);
    println!(
        "{what}: bob got 5 MB in {got:.1?}, all in {:.1?}",
        begun.elapsed()
    );
    assert!(begun.elapsed() < Duration::from_secs(20), "{what}");
}

fn contains(all: &[u8], part: &[u8]) -> bool {
    let start = &part[..part.len().min(64)];
    (0..all.len().saturating_sub(part.len() - 1).min(4096))
        .any(|at| all[at..].starts_with(start) && all[at..].starts_with(part))
}

/// Of 430 KB each.
const EVENTS: usize = 45;
pub const FULL: &str = "a FETCH 1:* BODY.PEEK[]";

/// Hundreds of connections that ask for all there is and read none of it. That others get their
/// letters fails without the turns. The loads from "mixed" to "folders" stay under the limit without
/// them too: for these it shows that they still do, not that the turns are what does it. That one
/// limit holds for all that waits is seen in "changes", where connections have to go. Each load gets a server
/// of its own, as what one held before would count for the next.
pub async fn unread_answers_keep_to_the_memory(mail: &mut Mail, each: usize) {
    let bait = Bait::new(mail).await;
    let bob = bob(mail).await;
    let many = |ask: &str| vec![ask; 30].join("\r\n");
    let only = std::env::var("LOAD_ONLY").ok();
    for (what, folder, ask) in [
        ("large", "large", FULL.to_string()),
        (
            "large, decoded",
            "large",
            "a FETCH 1:* BINARY.PEEK[1]".into(),
        ),
        ("large, pipelined", "large", many(FULL)),
        // Little of each, and the last has to be waited for.
        ("mixed", "mixed", "a FETCH 1:* BODY.PEEK[]<0.1>".into()),
        ("0.9 MB", "small", FULL.into()),
        (
            "wide headers",
            "wide",
            "a FETCH 1:* BODY.PEEK[HEADER]".into(),
        ),
        (
            "structure",
            "wide",
            "a FETCH 1:* (ENVELOPE BODYSTRUCTURE BODY.PEEK[HEADER.FIELDS (X-Wide)])".into(),
        ),
        ("numbers", "many", many("a UID SEARCH ALL")),
        (
            "flags",
            "many",
            many("a FETCH 1:* (UID FLAGS INTERNALDATE)"),
        ),
        // Each holds the list of its letters too, so not all have room.
        (
            "changes",
            "many",
            "a ENABLE QRESYNC\r\na SELECT many (QRESYNC ({V} 1))".into(),
        ),
        (
            "folders",
            "many",
            many("a LIST \"\" * RETURN (STATUS (MESSAGES SIZE))"),
        ),
    ] {
        for compressed in [false, true] {
            let what = format!("{what}, compressed {compressed}");
            if only.as_deref().is_some_and(|only| only != what) {
                continue;
            }
            mail.stop().await;
            if folder == "many" {
                // The server takes 2000 commands a minute for a mailbox.
                tokio::time::sleep(Duration::from_secs(61)).await;
            }
            mail.serve().await;
            let watch = Watch::new(mail);
            let open = bait.taken(each, folder, &ask, compressed).await;
            keeps_to_it(&watch, &what);
            others_go_on(&bob, &what).await;
            keeps_to_it(&watch, &format!("{} x {what}", open.len()));
            let left = watch.connections();
            println!("{left} connections left");
            // Only what isn't a letter can take more than there is room for.
            assert!(folder == "many" || left >= open.len(), "{what}");
            // Compressed, a list of changes mostly fits into the socket, and little waits.
            let is_cut = ask.contains("QRESYNC") && !compressed;
            assert!(!is_cut || left < open.len(), "{what}");
        }
    }
    if only.is_some_and(|only| only != "uploads") {
        return;
    }
    mail.stop().await;
    mail.serve().await;
    let watch = Watch::new(mail);
    let load = Load {
        text: Text::Ordinary,
        letters: 16,
        size: 24_000_000,
    };
    let _open = bait.taken(each, "large", FULL, true).await;
    load.stored(&bob, load.letters).await;
    keeps_to_it(&watch, "unread answers, and 16 x 24 MB stored");
}

/// What an answer names, and its bytes.
type Item<'a> = (&'a str, &'a [u8]);

/// Every way to ask for a letter gives its very bytes, though the client stops reading on the way
/// and others wait for their turns meanwhile.
pub async fn letters_come_byte_for_byte(mail: &Mail) {
    let user = mail.make_mailbox("carol", "customer.example").await;
    room(mail, &user).await;
    let texts: Vec<_> = (0..3).map(|n| packed(n, 9_000_000 + n, "")).collect();
    for text in &texts {
        store(&user, "INBOX", text).await;
    }
    let inner = packed(9, 6_000_000, "");
    let outer = format!(
        "Subject: outer\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
         --b\r\nContent-Type: text/plain\r\n\r\nhello\r\n--b\r\n\
         Content-Type: message/rfc822\r\n\r\n{inner}\r\n--b--\r\n"
    );
    store(&user, "INBOX", &outer).await;
    let (head, body) = texts[0].split_once("\r\n\r\n").unwrap();
    let head = format!("{head}\r\n\r\n");
    let code: String = body.split_whitespace().collect();
    let code = &code[..code.len() / 4 * 4];
    let plain = base64::engine::general_purpose::STANDARD.decode(code);
    let plain = plain.unwrap();
    let whole = texts[0].as_bytes();
    let inner_body = inner.split_once("\r\n\r\n").unwrap().1.as_bytes();
    let cases: Vec<(&str, Vec<Item>)> = vec![
        ("1 BODY.PEEK[]", vec![("BODY[]", whole)]),
        ("1 RFC822", vec![("RFC822", whole)]),
        (
            "1 (BODY.PEEK[]<1000.7000000> FLAGS BODY.PEEK[]<5.70000>)",
            vec![
                ("BODY[]<1000>", &whole[1000..7_001_000]),
                ("BODY[]<5>", &whole[5..70_005]),
            ],
        ),
        (
            "1 (BODY.PEEK[HEADER] BODY.PEEK[TEXT])",
            vec![
                ("BODY[HEADER]", head.as_bytes()),
                ("BODY[TEXT]", body.as_bytes()),
            ],
        ),
        ("1 BINARY.PEEK[1]", vec![("BINARY[1]", &plain)]),
        (
            "1 BINARY.PEEK[1]<100.5000000>",
            vec![("BINARY[1]<100>", &plain[100..5_000_100])],
        ),
        (
            "4 (BODY.PEEK[2] BODY.PEEK[2.TEXT] BODY.PEEK[1])",
            vec![
                ("BODY[2]", inner.as_bytes()),
                ("BODY[2.TEXT]", inner_body),
                ("BODY[1]", b"hello"),
            ],
        ),
        (
            "1:3 BODY.PEEK[]",
            texts.iter().map(|t| ("BODY[]", t.as_bytes())).collect(),
        ),
    ];
    // The server sends 32 KiB at once. With these, what is there to send gets as long as that just
    // when a letter ends or the next one begins.
    let small: Vec<_> = (1..=600)
        .map(|n: usize| {
            let digits = n.to_string().len();
            let len = [32_734, 32_737][n / 4 % 2] - digits;
            format!("{}\r\n", &packed(n, 40_000, "")[..len - 2])
        })
        .collect();
    let mut c = Line::imap_as(&user).await;
    c.imap("CREATE small").await;
    for group in small.chunks(20) {
        let group: String = group
            .iter()
            .map(|t| format!(" {{{}+}}\r\n{t}", t.len()))
            .collect();
        let said = c.imap(&format!("APPEND small{group}")).await;
        assert!(said.contains("a1 OK"), "{said}");
    }
    // They are always in line.
    let mut others = JoinSet::new();
    for n in 0..3 {
        let other = mail
            .make_mailbox(&format!("dave{n}"), "customer.example")
            .await;
        room(mail, &other).await;
        store(&other, "INBOX", &texts[0]).await;
        others.spawn(async move {
            let mut c = Line::imap_as(&other).await;
            c.imap("SELECT INBOX").await;
            loop {
                answer(&mut c, "z FETCH 1 BODY.PEEK[]", false, 1).await;
            }
        });
    }
    for compressed in [false, true] {
        {
            let mut c = Line::imap_as(&user).await;
            c.imap("SELECT small").await;
            let ask = "z FETCH 1:* BODY.PEEK[]";
            let got = answer(&mut c, ask, compressed, usize::MAX).await;
            let mut rest = &got[..];
            for (n, text) in small.iter().enumerate() {
                let (number, len) = (n + 1, text.len());
                let item = format!("* {number} FETCH (BODY[] {{{len}}}\r\n{text})\r\n");
                assert!(
                    rest.starts_with(item.as_bytes()),
                    "letter {n}, compressed {compressed}"
                );
                rest = &rest[item.len()..];
            }
            assert!(rest.starts_with(b"z OK"));
        }
        for (ask, parts) in &cases {
            let mut c = Line::imap_as(&user).await;
            c.imap("SELECT INBOX").await;
            let got = answer(&mut c, &format!("z FETCH {ask}"), compressed, 8).await;
            let mut at = 0;
            for (name, part) in parts {
                let mark = if name.starts_with("BINARY") { "~" } else { "" };
                let label = format!("{name} {mark}{{{}}}\r\n", part.len());
                let next = &got[at..];
                let found = next[..next.len().min(500)]
                    .windows(label.len())
                    .position(|w| w == label.as_bytes());
                let Some(found) = found else {
                    let shown = String::from_utf8_lossy(&next[..next.len().min(200)]);
                    panic!("{ask}, compressed {compressed}: no {label:?} in {shown:?}");
                };
                at += found + label.len();
                assert!(
                    got[at..].starts_with(part),
                    "{ask}, compressed {compressed}: {name}"
                );
                at += part.len();
            }
            let end = String::from_utf8_lossy(&got[at..]);
            assert!(
                end.len() < 200 && end.contains(")\r\nz OK"),
                "{ask}: {end:?}"
            );
        }
    }
}

/// The largest file with a letter in it.
fn largest(dir: &std::path::Path) -> Option<(u64, std::path::PathBuf)> {
    let entries = std::fs::read_dir(dir).ok()?.flatten();
    entries
        .filter_map(|e| match e.metadata().ok()? {
            m if m.is_dir() => largest(&e.path()),
            m => Some((m.len(), e.path())),
        })
        .max()
}

/// A letter that is deleted on its way still comes whole. If its text is gone, the connection ends,
/// and nothing false is sent.
pub async fn a_letter_that_goes_is_never_sent_wrong(mail: &Mail) {
    let user = mail.make_mailbox("erin", "customer.example").await;
    room(mail, &user).await;
    let mut other = Line::imap_as(&user).await;
    let text = packed(1, 24_000_000, "");
    let label = format!("BODY[] {{{}}}\r\n", text.len());
    for is_gone in [false, true] {
        assert!(other.imap("CREATE going").await.contains("a1 OK"));
        store(&user, "going", &text).await;
        let mut c = Line::imap_as(&user).await;
        c.imap("SELECT going").await;
        c.send_bytes(b"z FETCH 1 BODY.PEEK[]\r\n").await;
        let mut got = c.read_some().await;
        // Somebody else's turn ends this one's.
        let nudge = mail
            .make_mailbox(&format!("nudge{is_gone}"), "customer.example")
            .await;
        store(&nudge, "INBOX", "Subject: x\r\n\r\nx\r\n").await;
        other.imap("SELECT going").await;
        other.imap("STORE 1 +FLAGS (\\Deleted)").await;
        assert!(other.imap("EXPUNGE").await.contains("1 EXPUNGE"));
        assert!(other.imap("DELETE going").await.contains("a1 OK"));
        if is_gone {
            let (size, file) = largest(mail.data()).unwrap();
            assert!(size > 15_000_000, "{file:?}");
            std::fs::remove_file(file).unwrap();
        }
        loop {
            let more = c.read_some().await;
            got.extend(&more);
            if more.is_empty() || got.ends_with(b"completed\r\n") {
                break;
            }
        }
        let start = got.windows(label.len()).position(|w| w == label.as_bytes());
        let body = &got[start.unwrap() + label.len()..];
        if is_gone {
            assert!(body.len() < text.len(), "it was all sent before");
            assert!(text.as_bytes().starts_with(body));
        } else {
            assert!(body.starts_with(text.as_bytes()));
            assert!(got.ends_with(b"completed\r\n"));
        }
    }
}

/// Reads at 500 KB/s while others wait for turns, and gets it all.
pub async fn slow_ones_get_it_all_and_cut_ones_keep_nothing(mail: &Mail) {
    let bait = Bait::new(mail).await;
    let bob = bob(mail).await;
    let open = bait.taken(10, "large", FULL, false).await;
    let mut c = Line::imap_as(&bob).await;
    c.imap("SELECT INBOX").await;
    c.send_bytes(b"z FETCH 1 BODY.PEEK[]\r\n").await;
    let mut got = Vec::new();
    while !got.ends_with(b"completed\r\n") {
        let more = c.read_some().await;
        assert!(!more.is_empty(), "closed after {}", got.len());
        tokio::time::sleep(Duration::from_micros(2 * more.len() as u64)).await;
        got.extend(more);
    }
    assert!(contains(&got, packed(77, 5_000_000, "").as_bytes()));
    others_go_on(&bob, "80 unread").await;
    drop(open);
    others_go_on(&bob, "80 cut").await;
}

/// To measure by hand: a whole mailbox as a mail program fetches it, `LOAD_SYNC` letters.
pub async fn sync(mail: &Mail) {
    let letters: usize = std::env::var("LOAD_SYNC").unwrap().parse().unwrap();
    let user = mail.make_mailbox("alice", "customer.example").await;
    room(mail, &user).await;
    let mut c = Line::imap_as(&user).await;
    for (folder, count, size) in [("small", letters, 2_000), ("big", 45, 24_000_000)] {
        c.imap(&format!("CREATE {folder}")).await;
        let group = if size > 1_000_000 { 1 } else { 250 };
        for n in 0..count / group {
            let text = packed(n, size, "");
            let all = format!(" {{{}+}}\r\n{text}", text.len()).repeat(group);
            let said = c.imap(&format!("APPEND {folder}{all}")).await;
            assert!(said.contains("a1 OK"), "{said}");
        }
        for ask in [
            "(UID FLAGS)",
            "(UID ENVELOPE BODYSTRUCTURE)",
            "(UID BODY.PEEK[])",
        ] {
            for compressed in [false, true] {
                let mut c = Line::imap_as(&user).await;
                c.imap(&format!("SELECT {folder}")).await;
                let begun = Instant::now();
                let ask = format!("z FETCH 1:* {ask}");
                let got = answer(&mut c, &ask, compressed, 0).await.len();
                println!(
                    "{folder}, {ask}, compressed {compressed}: {got} in {:.1?}",
                    begun.elapsed()
                );
            }
        }
    }
}

/// As many requests at once as the server takes for calendars, and nobody reads the answers.
pub async fn unread_calendars_keep_to_the_memory(mail: &mut Mail) {
    let mut users = Vec::new();
    for n in 0..33 {
        users.push(
            mail.make_mailbox(&format!("cal{n}"), "customer.example")
                .await,
        );
    }
    let words = "COMMENT:some words of no use at all\r\n".repeat(12_000);
    let ask = |user: &Mailbox, method: &str, file: &str, more: &str, body: &str| {
        let (name, password) = user.login();
        let login = base64::engine::general_purpose::STANDARD.encode(format!("{name}:{password}"));
        let home = format!("/dav/cal/{}/default", name.replace('@', "%40"));
        format!(
            "{method} {home}/{file} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
             Authorization: Basic {login}\r\n{more}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    // The first ones have more than fits into one answer.
    for (n, user) in users.iter().enumerate() {
        room(mail, user).await;
        for event in 0..if n < 9 { EVENTS } else { 1 } {
            let text = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\nBEGIN:VEVENT\r\nUID:big{event}\r\n\
                 DTSTAMP:20260101T000000Z\r\nDTSTART:20260101T000000Z\r\nSUMMARY:big\r\n{words}\
                 END:VEVENT\r\nEND:VCALENDAR\r\n"
            );
            let mut c = Line::open(CLIENT, HTTP_PORT).await;
            let file = format!("{event}.ics");
            let kind = "Content-Type: text/calendar\r\n";
            c.send_bytes(ask(user, "PUT", &file, kind, &text).as_bytes())
                .await;
            let said = c.line().await;
            assert!(said.contains(" 201 "), "{said}");
        }
    }
    let all = "<?xml version=\"1.0\"?><C:calendar-query xmlns:D=\"DAV:\" \
               xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><D:prop><C:calendar-data/></D:prop>\
               <C:filter><C:comp-filter name=\"VCALENDAR\"/></C:filter></C:calendar-query>";
    let xml = "Depth: 1\r\nContent-Type: application/xml\r\n";
    let get = |user: &Mailbox| ask(user, "GET", "0.ics", "", "");
    let report = |user: &Mailbox| ask(user, "REPORT", "", xml, all);
    let (bob, others) = users.split_first().unwrap();
    // The server does four at once for a mailbox, and refuses more with a 400.
    let gets = others.iter().cycle().take(127).map(get).collect::<Vec<_>>();
    let reports = others[..8].iter().cycle().take(32).map(report).collect();
    for (what, asks) in [("GET", gets), ("REPORT", reports)] {
        mail.stop().await;
        mail.serve().await;
        let watch = Watch::new(mail);
        let mut open = Vec::new();
        for ask in &asks {
            let mut c = Line::open(CLIENT, HTTP_PORT).await;
            c.send_bytes(ask.as_bytes()).await;
            open.push(c);
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
        keeps_to_it(&watch, &format!("DAV {what}"));
        let begun = Instant::now();
        let mut c = Line::open(CLIENT, HTTP_PORT).await;
        c.send_bytes(get(bob).as_bytes()).await;
        assert!(c.line().await.contains(" 200 "));
        println!("bob in {:.1?}", begun.elapsed());
        assert!(begun.elapsed() < Duration::from_secs(20));
        keeps_to_it(&watch, &format!("{} x DAV {what}", open.len()));
        let mut said = BTreeMap::new();
        for c in &mut open {
            let start = c.read_some().await;
            let line = String::from_utf8_lossy(&start[..start.len().min(12)]).into_owned();
            *said.entry(line).or_insert(0) += 1;
        }
        println!("{said:?}");
    }
    // Events that have no room in an answer are named in it, and the others are there.
    let mut c = Line::open(CLIENT, HTTP_PORT).await;
    c.send_bytes(report(bob).as_bytes()).await;
    let mut got = Vec::new();
    loop {
        match c.read_some().await {
            more if more.is_empty() => break,
            more => got.extend(more),
        }
    }
    let got = String::from_utf8_lossy(&got);
    let count = |what: &str| got.matches(what).count();
    let (whole, refused) = (count("END:VCALENDAR"), count(" 507 "));
    println!("{whole} events and {refused} refused");
    assert!(whole > 30 && refused > 0 && whole + refused == EVENTS);
}

//! Whole address books and calendars that hold more than one request may, and requests with many
//! different names (docs/mail-vm.md).

use super::harness::*;
use super::memory::Watch;
use super::passing::mailboxes;
use super::requests::{PEAK, Request, XML, card, event, filler, put, request, xml};
use serde_json::json;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::time::{Duration, Instant};

/// How long one of the requests with many names may take, on a busy machine.
const SOON: Duration = Duration::from_secs(20);

/// Address books or calendars.
#[derive(Clone, Copy)]
struct Kind {
    home: &'static str,
    file: &'static str,
    make: &'static str,
}

const CARDS: Kind = Kind {
    home: "card",
    file: "vcf",
    make: "MKCOL",
};
const EVENTS: Kind = Kind {
    home: "cal",
    file: "ics",
    make: "MKCALENDAR",
};

impl Kind {
    fn path(self, whose: &str, name: &str) -> String {
        format!("/dav/{}/{whose}/{name}", self.home)
    }

    /// About 400 KB: a card with a picture of 300 KB, or an event with an alarm.
    fn item(self, uid: &str) -> String {
        if self.home == "card" {
            let line = "/9j/4AAQSkZJRgABAQEASABIAAD";
            let picture = line.repeat(400_000 / line.len());
            card(uid, &format!("PHOTO:data:image/jpeg;base64,{picture}\r\n"))
        } else {
            let alarm = "BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:x\r\nTRIGGER:-PT5M\r\n\
                         END:VALARM\r\n";
            event(uid, &format!("{}{alarm}", filler(400_000)))
        }
    }

    async fn filled(self, user: &Mailbox, name: &str, many: usize) {
        let path = self.path("{me}", name);
        asks(self.make, &path, "").done(user).await;
        for n in 0..many {
            let path = format!("PUT {path}/{n}.{}", self.file).leak();
            put(path, self.item(&format!("{name}-{n}")))
                .done(user)
                .await;
        }
    }

    /// The names of all that is in it, or none if it isn't there.
    async fn names(self, user: &Mailbox, path: &str) -> Option<BTreeSet<String>> {
        let props = "<D:prop><D:getetag/></D:prop>".to_string();
        let find = Request {
            headers: format!("Depth: 1\r\n{XML}"),
            body: xml("D:propfind", props),
            ..asks("PROPFIND", path, "")
        };
        let (status, body) = find.answer(user).await;
        if status.contains(" 404 ") {
            return None;
        }
        assert!(status.contains(" 207 "), "{path}: {status}");
        let hrefs = body.split("<D:href>").skip(1);
        let hrefs = hrefs.filter_map(|rest| rest.split("</D:href>").next());
        let hrefs = hrefs.filter(|href| href.ends_with(self.file));
        Some(
            hrefs
                .filter_map(|href| href.rsplit('/').next().map(String::from))
                .collect(),
        )
    }

    /// All `many` are there, each as it was stored.
    async fn has_all(self, user: &Mailbox, path: &str, name: &str, many: usize) {
        let names = self.names(user, path).await.expect("it is there");
        assert_eq!(names.len(), many, "{path}");
        for n in 0..many {
            let got = asks("GET", &format!("{path}/{n}.{}", self.file), "")
                .done(user)
                .await;
            assert!(got.contains(&format!("UID:{name}-{n}\r\n")), "{path} {n}");
            assert!(got.len() > 390_000, "{path} {n}: {}", got.len());
        }
    }
}

fn asks(method: &str, path: &str, headers: &str) -> Request {
    let line: &'static str = format!("{method} {path}").leak();
    request(line, line, headers, String::new())
}

fn to(path: &str) -> String {
    format!("Destination: {path}\r\nOverwrite: T\r\n")
}

/// A mailbox that belongs to a group, and the group as paths name it.
async fn with_a_group(mail: &Mail, name: &str) -> (Mailbox, String) {
    let user = mailboxes(mail, name, 1).await.remove(0);
    let found = mail
        .manage("x:Account/get", json!({"ids": [user.account_id]}))
        .await;
    let team = format!("{name}team");
    let group = json!({
        "@type": "Group",
        "name": team,
        "domainId": found["list"][0]["domainId"],
    });
    let made = mail
        .manage("x:Account/set", json!({"create": {"g": group}}))
        .await;
    let id = made["created"]["g"]["id"].as_str().unwrap();
    let joins = json!({"update": {&user.account_id: {"memberGroupIds": {id: true}}}});
    mail.manage("x:Account/set", joins).await;
    (user, format!("{team}%40customer.example"))
}

/// The request is done, and the program keeps to its memory.
async fn is_done(watch: &Watch, user: &Mailbox, request: Request) {
    let begun = Instant::now();
    watch.most();
    request.done(user).await;
    let (most, now) = watch.most();
    let took = begun.elapsed();
    println!(
        "{}: {took:.1?}, at most {most} MiB, now {now}",
        request.what
    );
    assert!(most <= PEAK, "{}: {most} MiB", request.what);
}

/// `n` as a short name of its own.
fn short(mut n: usize) -> String {
    let mut name = String::from("a");
    while n > 0 {
        name.push(char::from(b'a' + (n % 26) as u8));
        n /= 26;
    }
    name
}

fn different(many: usize, one: impl Fn(&str) -> String) -> String {
    (0..many).fold(String::new(), |mut all, n| {
        let _ = write!(all, "{}", one(&short(n)));
        all
    })
}

/// What asks for too much is told so, and what a program may well ask for is answered.
pub async fn many_names_are_answered_soon(mail: &mut Mail) {
    let user = mailboxes(mail, "names", 1).await.remove(0);
    let lines = "A:\r\n".repeat(110_000);
    for n in 0..3 {
        let uid = format!("no{n}");
        for (path, body) in [
            ("PUT /dav/cal/{me}/default/", event(&uid, &lines)),
            ("PUT /dav/card/{me}/default/", card(&uid, &lines)),
        ] {
            let file = if path.contains("card") { "vcf" } else { "ics" };
            put(format!("{path}{n}.{file}").leak(), body)
                .done(&user)
                .await;
        }
    }
    let include = |many| {
        let names = different(many, |name| format!("<{name}/>"));
        xml(
            "D:propfind",
            format!("<D:allprop/><D:include>{names}</D:include>"),
        )
    };
    let of_events = |many| {
        let names = different(many, |name| format!("<C:prop name=\"X-{name}\"/>"));
        let data = format!("<C:calendar-data><C:comp name=\"VEVENT\">{names}</C:comp>");
        let filter = "<C:filter><C:comp-filter name=\"VCALENDAR\"/></C:filter>";
        xml(
            "C:calendar-query",
            format!("<D:prop>{data}</C:calendar-data></D:prop>{filter}"),
        )
    };
    let of_cards = |many| {
        let names = different(many, |name| format!("<B:prop name=\"X-{name}\"/>"));
        let filter = "<B:filter><B:prop-filter name=\"FN\"/></B:filter>";
        xml(
            "B:addressbook-query",
            format!("<D:prop><B:address-data>{names}</B:address-data></D:prop>{filter}"),
        )
    };
    let depth = format!("Depth: 1\r\n{XML}");
    let mut late = Vec::new();
    for (what, line, few, many) in [
        (
            "included, of a calendar",
            "PROPFIND /dav/cal/{me}/default",
            include(200),
            include(130_000),
        ),
        (
            "included, of an address book",
            "PROPFIND /dav/card/{me}/default",
            include(200),
            include(130_000),
        ),
        (
            "included, of a person",
            "PROPFIND /dav/pal/{me}",
            include(200),
            include(130_000),
        ),
        (
            "of events",
            "REPORT /dav/cal/{me}/default",
            of_events(200),
            of_events(38_000),
        ),
        (
            "of cards",
            "REPORT /dav/card/{me}/default",
            of_cards(200),
            of_cards(38_000),
        ),
    ] {
        request(what, line, &depth, few).done(&user).await;
        let begun = Instant::now();
        let many = request(what, line, &depth, many);
        let Ok((status, body)) = tokio::time::timeout(SOON, many.answer(&user)).await else {
            println!("{what}: no answer after {SOON:?}");
            late.push(what);
            // It may be at it for minutes
            mail.kill().await;
            mail.serve().await;
            continue;
        };
        println!("{what}: {status} {body:.80} after {:.1?}", begun.elapsed());
        if !status.contains(" 403 ") || !body.contains("names more than") {
            late.push(what);
        }
    }
    assert!(late.is_empty(), "{late:?}");
}

pub async fn large_ones_are_deleted(mail: &mut Mail) {
    let user = mailboxes(mail, "deletes", 1).await.remove(0);
    let watch = Watch::new(mail);
    for (kind, many) in [(CARDS, 300), (EVENTS, 200)] {
        kind.filled(&user, "large", many).await;
        let path = kind.path("{me}", "large");
        assert_eq!(kind.names(&user, &path).await.unwrap().len(), many);
        is_done(&watch, &user, asks("DELETE", &path, "")).await;
        assert!(kind.names(&user, &path).await.is_none(), "{path}");
    }
}

pub async fn large_ones_are_copied_and_moved(mail: &mut Mail) {
    const MANY: usize = 150;
    let (user, team) = with_a_group(mail, "copies").await;
    let watch = Watch::new(mail);
    for kind in [CARDS, EVENTS] {
        kind.filled(&user, "large", MANY).await;
        let mine = kind.path("{me}", "large");
        let own_copy = kind.path("{me}", "copied");
        let copied = kind.path(&team, "copied");
        let moved = kind.path(&team, "moved");

        is_done(&watch, &user, asks("COPY", &mine, &to(&own_copy))).await;
        // Over what is there
        is_done(&watch, &user, asks("COPY", &mine, &to(&own_copy))).await;
        kind.has_all(&user, &own_copy, "large", MANY).await;
        is_done(&watch, &user, asks("DELETE", &own_copy, "")).await;

        is_done(&watch, &user, asks("COPY", &mine, &to(&copied))).await;
        kind.has_all(&user, &copied, "large", MANY).await;
        kind.has_all(&user, &mine, "large", MANY).await;

        is_done(&watch, &user, asks("MOVE", &mine, &to(&moved))).await;
        kind.has_all(&user, &moved, "large", MANY).await;
        assert!(kind.names(&user, &mine).await.is_none(), "{mine}");
        // Nothing of it is left under another name
        let home = asks("PROPFIND", &kind.path("{me}", ""), "Depth: 1\r\n");
        let home = home.done(&user).await;
        assert!(!home.contains("/large"), "{home}");
    }
}

/// Does `request`, and ends the program once `now` says so.
async fn interrupted(
    mail: &mut Mail,
    user: &Mailbox,
    request: Request,
    now: impl AsyncFn() -> bool,
) {
    let what = request.what;
    let asked = tokio::spawn({
        let user = user.clone();
        async move { request.ask(&user).await.0 }
    });
    while !now().await {
        assert!(!asked.is_finished(), "{what}: {:?}", asked.await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!asked.is_finished(), "{what}: done too soon");
    mail.kill().await;
    asked.abort();
    mail.serve().await;
    println!("{what}: interrupted");
}

pub async fn a_crash_in_between_loses_nothing(mail: &mut Mail) {
    const MANY: usize = 150;
    let (user, team) = with_a_group(mail, "crashes").await;
    for kind in [CARDS, EVENTS] {
        kind.filled(&user, "large", MANY).await;
        let mine = kind.path("{me}", "large");
        let moved = kind.path(&team, "moved");
        let count = async |path: &str| kind.names(&user, path).await.map_or(0, |all| all.len());

        // While it is copied, all of it is where it was
        let moves = || asks("MOVE", &mine, &to(&moved));
        interrupted(mail, &user, moves(), async || count(&moved).await > 0).await;
        assert!(count(&moved).await < MANY, "{moved}");
        kind.has_all(&user, &mine, "large", MANY).await;

        // While it is taken away, all of it is where it goes. It is moved over what is there
        let is_gone = async || kind.names(&user, &mine).await.is_none();
        interrupted(mail, &user, moves(), is_gone).await;
        kind.has_all(&user, &moved, "large", MANY).await;

        // A deletion is finished by the next
        let deletes = || asks("DELETE", &moved, "");
        interrupted(mail, &user, deletes(), async || count(&moved).await < MANY).await;
        assert!(count(&moved).await > 0, "{moved}");
        deletes().done(&user).await;
        assert!(kind.names(&user, &moved).await.is_none(), "{moved}");
    }
}

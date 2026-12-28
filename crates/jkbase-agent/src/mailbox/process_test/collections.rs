//! Whole address books and calendars that hold more than one request may, and requests with many
//! different names (docs/mail-vm.md).

use super::harness::*;
use super::memory::Watch;
use super::passing::mailboxes;
use super::requests::{PEAK, Request, XML, card, event, put, request, xml};
use serde_json::json;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::time::{Duration, Instant};

/// How long one of the requests with many names may take, on a busy machine.
const SOON: Duration = Duration::from_secs(5);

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
            let picture = noise(uid, 400_000);
            card(uid, &format!("PHOTO:data:image/jpeg;base64,{picture}\r\n"))
        } else {
            let alarm = "BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:x\r\nTRIGGER:-PT5M\r\n\
                         END:VALARM\r\n";
            event(uid, &format!("COMMENT:{}\r\n{alarm}", noise(uid, 400_000)))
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

/// So many letters that no compression makes much less of, the same for the same `uid`.
fn noise(uid: &str, many: usize) -> String {
    const LETTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut state = uid.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |state, byte| {
        (state ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    });
    (0..many)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            char::from(LETTERS[(state >> 58) as usize])
        })
        .collect()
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

/// Requests that are to be done while the program keeps to its memory, and those that weren't.
struct Done<'a> {
    user: &'a Mailbox,
    watch: Watch,
    failed: Vec<String>,
}

impl<'a> Done<'a> {
    fn new(mail: &Mail, user: &'a Mailbox) -> Self {
        Self {
            user,
            watch: Watch::new(mail),
            failed: Vec::new(),
        }
    }

    /// Whether it was done.
    async fn is_done(&mut self, request: Request) -> bool {
        let begun = Instant::now();
        self.watch.most();
        let (status, _) = request.answer(self.user).await;
        let (most, now) = self.watch.most();
        let took = begun.elapsed();
        let to = request.headers.lines().next().unwrap_or_default();
        let said = format!(
            "{} {to}: {status} after {took:.1?}, at most {most} MiB, now {now}",
            request.what
        );
        println!("{said}");
        let is_done = status.contains(" 20");
        if !is_done || most > PEAK {
            self.failed.push(said);
        }
        is_done
    }

    fn all(self) {
        assert!(self.failed.is_empty(), "{:#?}", self.failed);
    }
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
        format!("<propfind xmlns=\"DAV:\"><allprop/><include>{names}</include></propfind>")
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
            "included, of all calendars",
            "PROPFIND /dav/cal/",
            include(200),
            include(130_000),
        ),
        (
            "included, of all address books",
            "PROPFIND /dav/card/",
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
    let mut done = Done::new(mail, &user);
    for (kind, many) in [(CARDS, 300), (EVENTS, 200)] {
        kind.filled(&user, "large", many).await;
        let path = kind.path("{me}", "large");
        assert_eq!(kind.names(&user, &path).await.unwrap().len(), many);
        if done.is_done(asks("DELETE", &path, "")).await {
            assert!(kind.names(&user, &path).await.is_none(), "{path}");
        }
    }
    done.all();
}

pub async fn large_ones_are_copied_and_moved(mail: &mut Mail) {
    const MANY: usize = 150;
    let (user, team) = with_a_group(mail, "copies").await;
    let mut done = Done::new(mail, &user);
    for kind in [CARDS, EVENTS] {
        kind.filled(&user, "large", MANY).await;
        let mine = kind.path("{me}", "large");
        let own_copy = kind.path("{me}", "copied");
        let copied = kind.path(&team, "copied");
        let moved = kind.path(&team, "moved");

        // The second time over what is there
        for _ in 0..2 {
            if done.is_done(asks("COPY", &mine, &to(&own_copy))).await {
                kind.has_all(&user, &own_copy, "large", MANY).await;
            }
        }
        if done.is_done(asks("COPY", &mine, &to(&copied))).await {
            kind.has_all(&user, &copied, "large", MANY).await;
        }
        kind.has_all(&user, &mine, "large", MANY).await;
        if done.is_done(asks("MOVE", &mine, &to(&moved))).await {
            kind.has_all(&user, &moved, "large", MANY).await;
            // Nothing of it is left, under whatever name
            let home = asks("PROPFIND", &kind.path("{me}", ""), "Depth: 1\r\n");
            let home = home.done(&user).await;
            assert!(!home.contains("/large"), "{home}");
        }
        // Within the mailbox, where the events are in both for a while
        let last = kind.path("{me}", "last");
        if done.is_done(asks("MOVE", &own_copy, &to(&last))).await {
            kind.has_all(&user, &last, "large", MANY).await;
            assert!(kind.names(&user, &own_copy).await.is_none(), "{own_copy}");
        }
    }
    done.all();
}

/// How far what was interrupted had come.
#[derive(Debug, PartialEq)]
enum Came {
    TooShort,
    There,
    TooFar,
}

/// Does what `prepare` leads to again and again, and ends the program at another moment each time, until it
/// was in the midst of what `came` looks for.
async fn interrupted(
    mail: &mut Mail,
    user: &Mailbox,
    prepare: impl AsyncFn() -> Request,
    came: impl AsyncFn() -> Came,
) {
    let whole = prepare().await;
    let what = whole.what;
    let begun = Instant::now();
    whole.done(user).await;
    let all = begun.elapsed();
    let (mut from, mut until) = (Duration::ZERO, all);
    for tried in 1..=30 {
        // No two takes are as long as each other
        if until - from < all / 100 {
            (from, until) = (Duration::ZERO, all * 3 / 2);
        }
        let request = prepare().await;
        let moment = (from + until) / 2;
        // Its answer may never come
        let asked = tokio::time::timeout(moment, request.ask(user)).await;
        mail.kill().await;
        mail.serve().await;
        let came = came().await;
        println!("{what}: ended after {moment:.1?} of {all:.1?}: {came:?}");
        if let Ok((status, _)) = asked {
            assert!(status.contains(" 20"), "{what}: {status}");
        }
        match came {
            Came::TooShort => from = moment,
            Came::TooFar => until = moment,
            Came::There => {
                println!("{what}: interrupted at try {tried}");
                return;
            }
        }
    }
    panic!("{what}: never interrupted in its midst");
}

pub async fn a_crash_in_between_loses_nothing(mail: &mut Mail) {
    const MANY: usize = 150;
    let (user, team) = with_a_group(mail, "crashes").await;
    for kind in [CARDS, EVENTS] {
        kind.filled(&user, "large", MANY).await;
        let kept = kind.path("{me}", "large");
        let mine = kind.path("{me}", "goes");
        let moved = kind.path(&team, "moved");
        let count = async |path: &str| kind.names(&user, path).await.map(|all| all.len());
        let removed = async |path: &str| {
            let (status, _) = asks("DELETE", path, "").answer(&user).await;
            assert!(
                status.contains(" 204 ") || status.contains(" 404 "),
                "{path}: {status}"
            );
        };
        let copied = async || {
            asks("COPY", &kept, &to(&mine)).done(&user).await;
            asks("MOVE", &mine, &to(&moved))
        };
        // Whatever the moment, all of it is in one of the two
        let all_there = async || {
            let is_mine = count(&mine).await.is_some();
            let whole = if is_mine { &mine } else { &moved };
            kind.has_all(&user, whole, "large", MANY).await;
            is_mine
        };

        // While it is copied
        let to_nothing = async || {
            removed(&moved).await;
            copied().await
        };
        let is_copied = async || match (all_there().await, count(&moved).await) {
            (false, _) => Came::TooFar,
            (true, None | Some(0)) => Came::TooShort,
            (true, Some(many)) if many < MANY => Came::There,
            (true, Some(_)) => Came::TooFar,
        };
        interrupted(mail, &user, to_nothing, is_copied).await;

        // While it is taken away, here moved over what is there
        let home = kind.path("{me}", "");
        let aside = async || {
            let all = asks("PROPFIND", &home, "Depth: 1\r\n").done(&user).await;
            let at = all.find("/goes.moved-")?;
            let name = all[at + 1..].split(['/', '<']).next()?;
            Some(kind.path("{me}", name))
        };
        let over_it = async || {
            while let Some(left) = aside().await {
                asks("DELETE", &left, "").done(&user).await;
            }
            copied().await
        };
        let is_taken = async || match (all_there().await, aside().await) {
            (true, _) => Came::TooShort,
            (false, Some(_)) => Came::There,
            (false, None) => Came::TooFar,
        };
        interrupted(mail, &user, over_it, is_taken).await;
        let left = aside().await.unwrap();
        asks("DELETE", &left, "").done(&user).await;
        assert!(aside().await.is_none(), "{left}");

        // A deletion is finished by the next
        let deletes = async || {
            asks("COPY", &kept, &to(&moved)).done(&user).await;
            asks("DELETE", &moved, "")
        };
        let is_deleted = async || match count(&moved).await {
            Some(MANY) => Came::TooShort,
            Some(_) => Came::There,
            None => Came::TooFar,
        };
        interrupted(mail, &user, deletes, is_deleted).await;
        asks("DELETE", &moved, "").done(&user).await;
        assert!(count(&moved).await.is_none(), "{moved}");
        kind.has_all(&user, &kept, "large", MANY).await;
    }
}

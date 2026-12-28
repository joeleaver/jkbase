//! Requests about calendars and contacts that make the most of the 1 MiB each may have. Whatever one
//! asks for, it is answered or refused, takes only so much memory, and others go on
//! (docs/mail-vm.md).

use super::downloads::{bob, others_go_on};
use super::harness::*;
use super::memory::Watch;
use super::passing::{MOST, mailboxes, said};
use base64::Engine;
use jkbase_common::mailbox::HTTP_PORT;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::time::Duration;
use tokio::task::JoinSet;

/// The program has 460 MiB. Requests leave a third of that for the rest.
pub(super) const PEAK: usize = 300;
/// As many mailboxes ask at once.
const ASK: usize = 4;
const NS: &str = "xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\" \
                  xmlns:B=\"urn:ietf:params:xml:ns:carddav\"";
pub(super) const XML: &str = "Content-Type: application/xml\r\n";
const ICS: &str = "Content-Type: text/calendar\r\n";
const VCF: &str = "Content-Type: text/vcard\r\n";

/// `{me}` in all of it is the mailbox, as paths name it.
pub(super) struct Request {
    pub(super) what: &'static str,
    pub(super) method: &'static str,
    pub(super) path: &'static str,
    pub(super) headers: String,
    pub(super) body: String,
}

pub(super) fn request(
    what: &'static str,
    line: &'static str,
    headers: &str,
    body: String,
) -> Request {
    let (method, path) = line.split_once(' ').unwrap();
    assert!(body.len() <= MOST, "{what}: {}", body.len());
    let headers = headers.to_string();
    Request {
        what,
        method,
        path,
        headers,
        body,
    }
}

impl Request {
    pub(super) async fn ask(&self, user: &Mailbox) -> (String, String) {
        let (name, password) = user.login();
        let login = base64::engine::general_purpose::STANDARD.encode(format!("{name}:{password}"));
        let me = |text: &str| {
            text.replace("{me}", &name.replace('@', "%40"))
                .replace("{address}", &user.address)
        };
        let (path, headers, body) = (me(self.path), me(&self.headers), me(&self.body));
        let head = format!(
            "{} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Basic {login}\r\n\
             {headers}Content-Length: {}\r\n\r\n",
            self.method,
            body.len()
        );
        let asked = async {
            let mut c = Line::open(CLIENT, HTTP_PORT).await;
            c.send_bytes(head.as_bytes()).await;
            c.send_bytes(body.as_bytes()).await;
            said(&mut c, 0).await
        };
        let answered = tokio::time::timeout(Duration::from_secs(120), asked).await;
        answered.unwrap_or_else(|_| panic!("{}: no answer", self.what))
    }

    /// Waits whenever the mailbox has asked too often.
    pub(super) async fn answer(&self, user: &Mailbox) -> (String, String) {
        loop {
            let said = self.ask(user).await;
            if !said.0.contains(" 429 ") {
                return said;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    pub(super) async fn done(&self, user: &Mailbox) -> String {
        let (status, body) = self.answer(user).await;
        assert!(
            status.contains(" 20"),
            "{}: {status} {:.300}",
            self.what,
            body
        );
        body
    }
}

/// Each of `requests`, from several mailboxes at once, once each has done what is `before` it.
/// Every answer has the status beside its request, and the reason if one is there: a load that is refused for another reason than
/// expected, or that finds nothing there, is none.
async fn worst(mail: &Mail, before: Vec<Request>, requests: Vec<(Request, &str)>) {
    let bob = bob(mail).await;
    let users = mailboxes(mail, "asks", ASK).await;
    for user in &users {
        for request in &before {
            request.done(user).await;
        }
    }
    let watch = Watch::new(mail);
    for (request, expected) in requests {
        let (what, request) = (request.what, std::sync::Arc::new(request));
        let mut asked = JoinSet::new();
        for user in users.clone() {
            let request = request.clone();
            asked.spawn(async move { request.answer(&user).await });
        }
        let mut said = BTreeSet::new();
        let answered = tokio::select! {
            answered = asked.join_all() => answered,
            most = more_than_the_peak(&watch) => panic!("{what}: {most} MiB and more"),
        };
        for (status, body) in answered {
            let code = status.split(' ').nth(1).unwrap_or("none").to_string();
            let (status_due, reason) = expected.split_once(' ').unwrap_or((expected, ""));
            assert_eq!(code, status_due, "{what}: {status} {body:.300}");
            // The server says 412 of what it can't parse too, with `supported-calendar-data`.
            assert!(body.contains(reason), "{what}: {body:.600}");
            let why = body.split("<D:error").nth(1).unwrap_or_default();
            let why: String = why.chars().skip(60).take(200).collect();
            said.insert((code, body.len() >> 10, why));
        }
        others_go_on(&bob, what).await;
        let (most, now) = watch.most();
        println!("{what}: {said:?}, at most {most} MiB, now {now}");
        assert!(most <= PEAK, "{what}: {most} MiB");
    }
}

/// Ends once the program has that much, without waiting for what it still may take.
async fn more_than_the_peak(watch: &Watch) -> usize {
    loop {
        let most = watch.so_far();
        if most > PEAK {
            return most;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn long_name(len: usize) -> String {
    format!("urn:{}", "n".repeat(len))
}

pub(super) fn xml(root: &str, inside: String) -> String {
    format!(
        "<{root} {NS}>{inside}</{}>",
        root.split(' ').next().unwrap()
    )
}

fn calendar(inside: &str) -> String {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:x\r\n{inside}END:VCALENDAR\r\n")
}

pub(super) fn event(uid: &str, more: &str) -> String {
    calendar(&format!(
        "BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20260101T000000Z\r\nDTSTART:20260101T000000Z\r\n\
         DTEND:20260101T010000Z\r\nSUMMARY:{uid}\r\n{more}END:VEVENT\r\n"
    ))
}

pub(super) fn card(uid: &str, more: &str) -> String {
    format!("BEGIN:VCARD\r\nVERSION:4.0\r\nUID:{uid}\r\nFN:{uid}\r\n{more}END:VCARD\r\n")
}

pub(super) fn put(path: &'static str, body: String) -> Request {
    let kind = if path.ends_with(".ics") { ICS } else { VCF };
    request("put", path, kind, body)
}

/// Lists of names that properties are asked for or set with.
fn names() -> Vec<(&'static str, String)> {
    let within = |more: &str| {
        let long = long_name(500_000);
        format!("<D:prop xmlns:L=\"{long}\">{more}</D:prop>")
    };
    let nested = format!("<x>{}</x>", "<a/>".repeat(240_000));
    let attributes: String = (0..90_000).fold(String::new(), |mut all, n| {
        let _ = write!(all, " a{n}=\"\"");
        all
    });
    vec![
        ("one long namespace", within(&"<L:a/>".repeat(70_000))),
        (
            "many names",
            format!("<D:prop>{}</D:prop>", "<a/>".repeat(240_000)),
        ),
        ("many nodes in one", format!("<D:prop>{nested}</D:prop>")),
        (
            "many attributes",
            format!("<D:prop><x{attributes}/></D:prop>"),
        ),
        (
            "attributes in a long namespace",
            within(&format!("<x{}/>", " L:a=\"\"".repeat(60_000))),
        ),
    ]
}

pub async fn propfind(mail: &Mail) {
    let depth = format!("Depth: 1\r\n{XML}");
    let find = "PROPFIND /dav/cal/{me}/default";
    let mut requests: Vec<_> = names()
        .into_iter()
        .map(|(what, props)| request(what, find, &depth, xml("D:propfind", props)))
        .zip(["507", "403", "400", "207", "207"])
        .collect();
    let long: String = (0..1000).map(|n| format!("<p{n:0900}/>")).collect();
    let include = format!("<D:allprop/><D:include>{long}</D:include>");
    let times = |name: &str, many| format!("<D:prop>{}</D:prop>", name.repeat(many));
    let (data, zone) = ("<C:calendar-data/>", "<C:calendar-timezone/>");
    // A request may name 1024 properties and 512 parts, and an event counts for 64 of these.
    for (what, asked, code) in [
        ("included names", include, "207"),
        ("events too many times", times(data, 50_000), "403"),
        ("events many times", times(data, 8), "207"),
        ("a time zone too many times", times(zone, 40_000), "403"),
        ("a time zone many times", times(zone, 1000), "507"),
    ] {
        let asks = request(what, find, &depth, xml("D:propfind", asked));
        requests.push((asks, code));
    }
    let set = format!(
        "<D:set><D:prop><C:calendar-timezone>{}</C:calendar-timezone></D:prop></D:set>",
        calendar(&format!(
            "BEGIN:VTIMEZONE\r\nTZID:Europe/Oslo\r\n{}BEGIN:STANDARD\r\nDTSTART:19700101T000000\r\n\
             TZOFFSETFROM:+0100\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\n",
            "COMMENT:some words of no use at all\r\n".repeat(10_000)
        ))
    );
    let set = xml("D:propertyupdate", set);
    let mut before = vec![request("zone", "PROPPATCH /dav/cal/{me}/default", XML, set)];
    before.push(put(
        "PUT /dav/cal/{me}/default/big.ics",
        event("big", &filler(400_000)),
    ));
    before.push(put("PUT /dav/cal/{me}/default/a.ics", event("a", "")));
    worst(mail, before, requests).await;
}

pub(super) fn filler(size: usize) -> String {
    let line = "COMMENT:some words of no use at all\r\n";
    line.repeat(size / line.len())
}

pub async fn changes(mail: &Mail) {
    let mut requests = Vec::new();
    let codes = [
        ["507", "507", "507", "507"],
        ["403", "403", "403", "413"],
        ["207", "403", "403", "413"],
        ["207", "403", "403", "413"],
        ["507", "507", "507", "507"],
    ];
    for ((what, props), codes) in names().into_iter().zip(codes) {
        let set = format!("<D:set>{props}</D:set>");
        let owner = props.replace("D:prop", "D:owner");
        let scope = "<D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype>";
        let bodies = [
            (
                "PROPPATCH /dav/cal/{me}/default",
                xml("D:propertyupdate", set.clone()),
            ),
            ("MKCOL /dav/card/{me}/made", xml("D:mkcol", set.clone())),
            ("MKCALENDAR /dav/cal/{me}/made", xml("C:mkcalendar", set)),
            (
                "LOCK /dav/cal/{me}/default",
                xml("D:lockinfo", format!("{scope}{owner}")),
            ),
        ];
        for ((line, body), code) in bodies.into_iter().zip(codes) {
            requests.push((request(what, line, XML, body), code));
        }
    }
    worst(mail, Vec::new(), requests).await;
}

pub async fn reports(mail: &Mail) {
    let depth = format!("Depth: 1\r\n{XML}");
    let (cal, book) = (
        "REPORT /dav/cal/{me}/default",
        "REPORT /dav/card/{me}/default",
    );
    let mut requests = Vec::new();
    let mut ask = |what, code, line, root: &str, inside: String| {
        requests.push((request(what, line, &depth, xml(root, inside)), code));
    };
    let range = "start=\"20260101T000000Z\" end=\"20400101T000000Z\"";
    let filter = "<C:filter><C:comp-filter name=\"VCALENDAR\"/></C:filter>";
    ask(
        "every recurrence",
        "507",
        cal,
        "C:calendar-query",
        format!("<D:prop><C:calendar-data><C:expand {range}/></C:calendar-data></D:prop>{filter}"),
    );
    let href = "<D:href>/dav/cal/{me}/default/big.ics</D:href>";
    let data = "<D:prop><D:getetag/><C:calendar-data/></D:prop>";
    ask(
        "one event many times",
        "207",
        cal,
        "C:calendar-multiget",
        format!("{data}{}", href.repeat(14_000)),
    );
    let href = "<D:href>/x</D:href>";
    ask(
        "what isn't there",
        "207",
        cal,
        "C:calendar-multiget",
        format!("{data}{}", href.repeat(50_000)),
    );
    let href = "<D:href>/dav/card/{me}/default/big.vcf</D:href>";
    let card = "<D:prop><D:getetag/><B:address-data/></D:prop>";
    ask(
        "one card many times",
        "207",
        book,
        "B:addressbook-multiget",
        format!("{card}{}", href.repeat(14_000)),
    );
    // A filter may have 256 elements.
    for (what, many, code) in [
        ("too many filters", 38_000, "403"),
        ("many filters", 250, "207"),
    ] {
        let filters = "<B:prop-filter name=\"FN\"/>".repeat(many);
        let inside = format!("{card}<B:filter>{filters}</B:filter>");
        ask(what, code, book, "B:addressbook-query", inside);
    }
    for (what, many, code) in [
        ("too many filters of events", 30_000, "403"),
        ("many filters of events", 250, "207"),
    ] {
        let filters = "<C:comp-filter name=\"VEVENT\"/>".repeat(many);
        let filter = format!("<C:comp-filter name=\"VCALENDAR\">{filters}</C:comp-filter>");
        let inside = format!("{data}<C:filter>{filter}</C:filter>");
        ask(what, code, cal, "C:calendar-query", inside);
    }
    ask(
        "when is one busy",
        "200",
        cal,
        "C:free-busy-query",
        format!("<C:time-range {range}/>"),
    );
    let property = "<D:property name=\"owner\"><D:property name=\"displayname\"/></D:property>";
    for (what, many, code) in [
        ("expanded too far", 12_000, "403"),
        ("expanded", 500, "207"),
    ] {
        ask(what, code, cal, "D:expand-property", property.repeat(many));
    }
    let codes = ["507", "403", "400", "207", "207"];
    for ((what, props), code) in names().into_iter().zip(codes) {
        ask(
            what,
            code,
            cal,
            "D:sync-collection",
            format!("<D:sync-token/><D:sync-level>1</D:sync-level>{props}"),
        );
        ask(
            what,
            code,
            "REPORT /dav/pal/",
            "D:principal-match",
            format!("<D:self/>{props}"),
        );
    }
    let daily = format!("RRULE:FREQ=DAILY\r\n{}", filler(400_000));
    let before = vec![
        put("PUT /dav/cal/{me}/default/big.ics", event("big", &daily)),
        put(
            "PUT /dav/card/{me}/default/big.vcf",
            self::card("big", &filler(400_000).replace("COMMENT", "NOTE")),
        ),
    ];
    worst(mail, before, requests).await;
}

/// Events and cards that say little in many pieces, and questions about many people's time.
pub async fn stored(mail: &Mail) {
    let mut requests = Vec::new();
    let commas = ",".repeat(480_000);
    let people = |many: usize| -> String {
        (0..many).fold("ORGANIZER:mailto:{address}\r\n".into(), |mut all, n| {
            let _ = write!(all, "ATTENDEE:mailto:p{n}@else.example\r\n");
            all
        })
    };
    let dates: String = (0..28_000)
        .map(|n| format!("RDATE:{}0101T{:06}Z\r\n", 1000 + n % 8000, n % 24 * 10_000))
        .collect();
    // The most that one may have of each (the server's MAX_USER_*).
    let categories: Vec<_> = (0..64).map(|n| format!("{n:0128}")).collect();
    for (what, more, code) in [
        (
            "an event of commas",
            format!("CATEGORIES:{commas}\r\n"),
            "412 <A:valid-calendar-data/>",
        ),
        ("an event of short lines", "A:\r\n".repeat(120_000), "201"),
        (
            "an event of parameters",
            format!("A{}:x\r\n", ";B=".repeat(150_000)),
            "204",
        ),
        ("an event with many people", people(12_000), "403"),
        (
            "an event with many dates",
            dates[..dates.len().min(500_000) / 25 * 25].into(),
            "204",
        ),
        (
            "many parts",
            "BEGIN:VALARM\r\nEND:VALARM\r\n".repeat(17_000),
            "412 <A:valid-calendar-data/>",
        ),
        (
            "as many categories as may be",
            format!("CATEGORIES:{}\r\n", categories.join(",")),
            "204",
        ),
        (
            "as many alarms as may be",
            "BEGIN:VALARM\r\nEND:VALARM\r\n".repeat(32),
            "204",
        ),
    ] {
        let line = "PUT /dav/cal/{me}/default/x.ics";
        requests.push((request(what, line, ICS, event("x", &more)), code));
    }
    for (what, more, code) in [
        (
            "a card of commas",
            format!("CATEGORIES:{commas}\r\n"),
            "201",
        ),
        ("a card of short lines", "A:\r\n".repeat(120_000), "204"),
        (
            "a card of parameters",
            format!("A{}:x\r\n", ";B=".repeat(150_000)),
            "204",
        ),
    ] {
        let line = "PUT /dav/card/{me}/default/x.vcf";
        requests.push((request(what, line, VCF, card("x", &more)), code));
    }

    let asked: String = (0..5_000)
        .map(|n| format!("ATTENDEE;X={n}:mailto:{{address}}\r\n"))
        .collect();
    let tagged: String = (0..5_000)
        .map(|n| format!("ATTENDEE:mailto:asks0+{n}@customer.example\r\n"))
        .collect();
    for (what, people, code) in [
        ("one person many times", asked, "200"),
        ("many names of one", tagged, "507"),
    ] {
        let busy = calendar(&format!(
            "METHOD:REQUEST\r\nBEGIN:VFREEBUSY\r\nUID:b\r\nDTSTAMP:20260101T000000Z\r\n\
             DTSTART:20260101T000000Z\r\nDTEND:20260201T000000Z\r\n\
             ORGANIZER;CN={}:mailto:{{address}}\r\n{people}END:VFREEBUSY\r\n",
            "o".repeat(200_000)
        ));
        let asks = request(what, "POST /dav/itip/{me}/outbox", ICS, busy);
        requests.push((asks, code));
    }
    worst(mail, Vec::new(), requests).await;
}

/// Calendars of large events are copied, moved, asked for and deleted. Those with alarms are read
/// whole for it.
pub async fn copies(mail: &Mail) {
    let none = String::new;
    let mut before = vec![request("made", "MKCALENDAR /dav/cal/{me}/some", "", none())];
    let alarm =
        "BEGIN:VALARM\r\nACTION:DISPLAY\r\nDESCRIPTION:x\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n";
    for (calendar, many, more) in [("some", 40, ""), ("default", 200, alarm)] {
        for n in 0..many {
            let path: &'static str = format!("PUT /dav/cal/{{me}}/{calendar}/{n}.ics").leak();
            let more = format!("{}{more}", filler(430_000));
            before.push(put(path, event(&format!("{calendar}{n}"), &more)));
        }
    }
    let to = |name: &str| format!("Destination: /dav/cal/{{me}}/{name}\r\nOverwrite: T\r\n");
    let depth = format!("Depth: 1\r\n{XML}");
    let query = "<D:prop><D:getetag/></D:prop><C:filter><C:comp-filter name=\"VCALENDAR\">\
                 <C:comp-filter name=\"VTODO\"/></C:comp-filter></C:filter>";
    let query = xml("C:calendar-query", query.into());
    let requests = [
        ("copied", "COPY /dav/cal/{me}/some", to("two"), "201"),
        ("moved", "MOVE /dav/cal/{me}/two", to("three"), "201"),
        ("deleted", "DELETE /dav/cal/{me}/three", none(), "204"),
        (
            "many copied",
            "COPY /dav/cal/{me}/default",
            to("four"),
            "201",
        ),
        (
            "many moved",
            "MOVE /dav/cal/{me}/default",
            to("five"),
            "201",
        ),
        // "five" is the default calendar now, and that one stays.
        ("many deleted", "DELETE /dav/cal/{me}/four", none(), "204"),
    ];
    let requests =
        requests.map(|(what, line, headers, code)| (request(what, line, &headers, none()), code));
    let line = "REPORT /dav/cal/{me}/default";
    let mut all = vec![(request("many asked for", line, &depth, query), "207")];
    all.extend(requests);
    worst(mail, before, all).await;
}

/// Somebody with many events and contacts gets all of them, as the usual programs ask for them.
pub async fn a_large_calendar_and_address_book_are_synced(mail: &Mail) {
    const MANY: usize = 2000;
    let user = &mailboxes(mail, "honest", 1).await[0];
    let props = "<D:prop><D:getetag/><D:getcontenttype/><D:resourcetype/><D:displayname/></D:prop>";
    let watch = Watch::new(mail);
    for (home, file, get, data) in [
        ("cal", "ics", "C:calendar-multiget", "<C:calendar-data/>"),
        ("card", "vcf", "B:addressbook-multiget", "<B:address-data/>"),
    ] {
        for n in 0..MANY {
            let path: &'static str = format!("PUT /dav/{home}/{{me}}/default/{n}.{file}").leak();
            let uid = format!("no{n}");
            let body = if home == "cal" {
                event(&uid, &format!("LOCATION:Room {n}\r\n{}", filler(1500)))
            } else {
                card(
                    &uid,
                    &format!(
                        "EMAIL:{n}@else.example\r\nTEL:{n}\r\n{}",
                        filler(1500).replace("COMMENT", "NOTE")
                    ),
                )
            };
            put(path, body).done(user).await;
        }
        let depth = format!("Depth: 1\r\n{XML}");
        let line: &'static str = format!("REPORT /dav/{home}/{{me}}/default").leak();
        let (mut found, mut token) = (BTreeSet::new(), String::new());
        for _ in 0..10 {
            let inside = format!(
                "<D:sync-token>{token}</D:sync-token><D:sync-level>1</D:sync-level>{props}"
            );
            let said = request("sync", line, &depth, xml("D:sync-collection", inside))
                .done(user)
                .await;
            let before = found.len();
            found.extend(said.split("<D:href>").skip(1).filter_map(|rest| {
                let href = rest.split("</D:href>").next()?;
                href.ends_with(file).then(|| href.to_string())
            }));
            token = said
                .split("<D:sync-token>")
                .nth(1)
                .and_then(|t| t.split("</").next())
                .expect("a token")
                .into();
            if found.len() == before {
                break;
            }
        }
        assert_eq!(found.len(), MANY, "{home}");
        let hrefs: String = found
            .iter()
            .map(|href| format!("<D:href>{href}</D:href>"))
            .collect();
        let inside = format!("<D:prop><D:getetag/>{data}</D:prop>{hrefs}");
        let mut got = String::new();
        // At once, if the server gives so many, and else what is missing again.
        let all: Vec<&String> = found.iter().collect();
        let said = request("all", line, &depth, xml(get, inside))
            .done(user)
            .await;
        got.push_str(&said);
        for part in all.chunks(500) {
            let hrefs: String = part
                .iter()
                .map(|href| format!("<D:href>{href}</D:href>"))
                .collect();
            let inside = format!("<D:prop><D:getetag/>{data}</D:prop>{hrefs}");
            let said = request("a part", line, &depth, xml(get, inside))
                .done(user)
                .await;
            assert_eq!(said.matches("UID:no").count(), part.len(), "{home}");
        }
        println!(
            "{home}: {} of {MANY} at once",
            got.matches("UID:no").count()
        );
        assert_eq!(got.matches("UID:no").count(), MANY, "{home}");
    }
    let (most, now) = watch.most();
    println!("synced: at most {most} MiB, now {now}");
    assert!(most <= PEAK, "{most} MiB");
}

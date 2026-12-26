//! The calendars and contacts of the fake mailbox, as Stalwart shows them over WebDAV.

use super::server::{Mailbox, Reply, status};
use serde_json::{Value, json};

pub const HOME: &str = "/dav/cal/alice%40example.com/";
pub const CARDS: &str = "/dav/card/alice%40example.com/";

/// A calendar or address book: its name in a path, the one that is shown, and what is in it, by a
/// number that stays when the thing is renamed.
#[derive(Clone, Default)]
pub struct Group {
    pub name: &'static str,
    pub shown: Option<&'static str>,
    pub items: Vec<(usize, String, Vec<u8>)>,
}

impl Group {
    pub fn of(name: &'static str, items: usize) -> Self {
        let item = |n| (n, format!("{n}.x"), format!("{name} {n}\r\n").into_bytes());
        Self {
            name,
            shown: Some(name),
            items: (0..items).map(item).collect(),
        }
    }
}

/// What a test gets of a request, which must be in order.
pub fn arguments(method: &str, path: &str, head: &str, body: &[u8]) -> Value {
    let body = std::str::from_utf8(body).unwrap();
    match method {
        "GET" => json!(path),
        "PROPFIND" => {
            assert!(head.contains("depth: 1\r\n"), "{head}");
            assert!(body.contains("resourcetype") && body.contains("displayname"));
            json!(path)
        }
        "REPORT" => {
            let between = |from: &str, to: &str| {
                let rest = body.split_once(from).unwrap().1;
                rest.split_once(to).unwrap().0.to_string()
            };
            assert_eq!(
                between("<D:nresults>", "<"),
                crate::export::dav::ITEMS_PAGE.to_string()
            );
            json!({"path": path, "token": between("<D:sync-token>", "</D:sync-token>")})
        }
        other => panic!("an export asked {other} of {path}"),
    }
}

pub fn list(inside: &str) -> Reply {
    let all = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><D:multistatus xmlns:D=\"DAV:\" \
         xmlns:A=\"urn:ietf:params:xml:ns:caldav\">{inside}</D:multistatus>"
    );
    let head = format!(
        "HTTP/1.1 207 Multi-Status\r\ncontent-length: {}\r\n\r\n",
        all.len()
    );
    Reply::Raw([head, all].concat().into_bytes())
}

/// A collection called `shown`, if it has a name.
pub fn collection(href: &str, shown: Option<&str>) -> String {
    let none = "<D:propstat><D:prop><D:displayname/></D:prop>\
                <D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>";
    let shown = shown.map(|s| {
        let s = quick_xml::escape::escape(s);
        format!("<D:displayname>{s}</D:displayname>")
    });
    format!(
        "<D:response><D:href>{href}</D:href><D:propstat><D:prop><D:resourcetype><D:collection/>\
         <A:calendar/></D:resourcetype>{}</D:prop><D:status>HTTP/1.1 200 OK</D:status>\
         </D:propstat>{}</D:response>",
        shown.as_deref().unwrap_or_default(),
        if shown.is_none() { none } else { "" }
    )
}

pub fn thing(href: &str) -> String {
    format!(
        "<D:response><D:href>{href}</D:href><D:propstat><D:prop><D:resourcetype/></D:prop>\
         <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
    )
}

/// Only a status, as of the collection itself when there is more: 507.
pub fn only(href: &str, code: u16) -> String {
    format!(
        "<D:response><D:href>{href}</D:href><D:status>HTTP/1.1 {code} x y</D:status>\
         <D:error><D:number-of-matches-within-limits/></D:error></D:response>"
    )
}

pub fn token(token: &str) -> String {
    format!("<D:sync-token>{token}</D:sync-token>")
}

impl Mailbox {
    pub fn dav(&self, method: &str, arguments: &Value) -> Reply {
        let path = arguments.as_str().or_else(|| arguments["path"].as_str());
        let path = path.unwrap();
        let (home, groups) = match path.strip_prefix(HOME) {
            Some(_) => (HOME, &self.calendars),
            None => (CARDS, &self.contacts),
        };
        let rest = path.strip_prefix(home).expect(path);
        if method == "PROPFIND" {
            assert_eq!(rest, "");
            let groups = groups
                .iter()
                .map(|g| collection(&format!("{home}{}/", g.name), g.shown));
            let own = collection(home, Some("alice@example.com"));
            return list(&(own + &groups.collect::<String>()));
        }
        let (name, item) = rest.split_once('/').unwrap();
        let Some(group) = groups.iter().find(|g| g.name == name) else {
            return status(404);
        };
        if method == "GET" {
            return match group.items.iter().find(|i| i.1 == item) {
                Some((.., text)) => {
                    Reply::Raw([super::server::head(text.len()), text.clone()].concat())
                }
                None => status(404),
            };
        }
        // The collection itself is the first of a list without a token, and counts.
        let said = arguments["token"].as_str().unwrap();
        let from = said.strip_prefix("after&amp;").map(|n| n.parse().unwrap());
        let mut left = group.items.iter().filter(|i| from.is_none_or(|n| i.0 > n));
        let most = crate::export::dav::ITEMS_PAGE - usize::from(from.is_none());
        let page: Vec<_> = left.by_ref().take(most).collect();
        let mut said = String::new();
        if from.is_none() {
            said += &collection(path, group.shown);
        }
        for (_, name, _) in &page {
            said += &thing(&format!("{path}{name}"));
        }
        if left.next().is_some() {
            said += &only(path, 507);
            said += &token(&format!("after&amp;{}", page.last().unwrap().0));
        } else {
            said += &token("the end");
        }
        list(&said)
    }
}

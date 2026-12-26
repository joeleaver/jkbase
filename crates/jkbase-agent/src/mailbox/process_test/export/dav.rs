//! The calendars and contacts of an export (design §8.5).

use super::*;

/// Some pages, and under the 1000 requests a minute that a client may make.
const EVENTS: usize = 510;
const CAL: &str = "/dav/cal/lena%40g.example/";
const CARD: &str = "/dav/card/lena%40g.example/";
/// A name in a path that has all a client may put there, and one that is shown.
const TRIPS: (&str, &str) = ("trips%20%C3%BC%27%25%2B", "Trips & <Übersee>/..");

fn event(n: usize) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//t//EN\r\nBEGIN:VEVENT\r\nUID:e{n}\r\n\
         DTSTAMP:20260101T000000Z\r\nDTSTART:20990101T100000Z\r\nDTEND:20990101T110000Z\r\n\
         RRULE:FREQ=DAILY\r\nSUMMARY:event {n} ü\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

/// Of the version the program doesn't write by itself, with a picture's worth of bytes.
fn contact(n: usize) -> String {
    let photo = "QUJD".repeat(5000);
    format!(
        "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:c{n}\r\nFN:Contact {n}\r\nN:{n};Contact;;;\r\n\
         PHOTO;ENCODING=b;TYPE=JPEG:{photo}\r\nEND:VCARD\r\n"
    )
}

impl Person {
    async fn ask(&self, method: &str, path: &str, kind: &str, body: &str) -> Answer {
        let headers = [("content-type", kind)];
        http(
            CLIENT,
            Some(self.ordinary.login()),
            method,
            path,
            &headers,
            body,
        )
        .await
    }

    pub async fn calendars_and_contacts_are_read_as_a_client_gets_them(&self) {
        let (dir, shown) = TRIPS;
        let escaped = shown.replace('&', "&amp;").replace('<', "&lt;");
        let make = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><C:mkcalendar xmlns:D=\"DAV:\" \
             xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><D:set><D:prop><D:displayname>{escaped}\
             </D:displayname></D:prop></D:set></C:mkcalendar>"
        );
        let trips = format!("{CAL}{dir}/");
        let a = self
            .ask("MKCALENDAR", &trips, "application/xml", &make)
            .await;
        assert!(a.status.is_success(), "{}: {}", a.status, a.body);
        let mut put = Vec::new();
        for n in 0..EVENTS {
            put.push((format!("{CAL}default/{n}.ics"), event(n)));
        }
        // As long as a client likes.
        let name = "%C3%BC".repeat(300);
        put.push((format!("{trips}a%20%C3%9F%2C%26{name}.ics"), event(EVENTS)));
        for n in 0..3 {
            put.push((format!("{CARD}default/{n}.vcf"), contact(n)));
        }
        let mut expected = BTreeSet::new();
        for (path, text) in &put {
            let kind = match path.starts_with(CAL) {
                true => "text/calendar; charset=utf-8",
                false => "text/vcard; charset=utf-8",
            };
            let a = self.ask("PUT", path, kind, text).await;
            assert_eq!(a.status, 201, "{path}: {}", a.body);
        }
        // Those at the ends of it all, to the byte.
        for (path, _) in put.iter().rev().take(10).chain(&put[..10]) {
            let a = self.ask("GET", path, "text/plain", "").await;
            assert_eq!(a.status, 200, "{path}");
            expected.insert(a.body.into_bytes());
        }

        let (counts, files) = self.read(None).await.unwrap();
        let is = (counts.calendars, counts.events, counts.contacts);
        assert_eq!(is, (2, EVENTS as u64 + 1, 3), "{counts:?}");
        assert_eq!(counts.address_books, 1);
        let there: BTreeSet<_> = files.iter().map(|(_, text)| text.clone()).collect();
        assert!(expected.is_subset(&there), "not what a client gets");
        let under = |top: &str| {
            let all = files.iter().filter(|(path, _)| path.starts_with(top));
            all.map(|(_, text)| String::from_utf8(text.clone()).unwrap())
                .collect::<Vec<_>>()
        };
        let events = under("calendars/");
        for n in 0..=EVENTS {
            let mine = |e: &&String| e.contains(&format!("SUMMARY:event {n} ü\r\n"));
            assert_eq!(events.iter().filter(mine).count(), 1, "event {n}");
        }
        assert_eq!(under("contacts/").len(), 3);
        let (_, names) = files.iter().find(|(p, _)| p == "calendars.json").unwrap();
        let names: Vec<Value> = serde_json::from_slice(names).unwrap();
        let trips = names.iter().find(|c| c["name"] == shown).expect(shown);
        let dir = trips["directory"].as_str().unwrap();
        assert_eq!(under(&format!("calendars/{dir}/")).len(), 1);
    }

    /// Through WebDAV, which it needs to read.
    pub async fn its_password_changes_no_calendar(&self, other: &Mailbox) {
        let own = format!("{CAL}default/0.ics");
        let new = format!("{CAL}default/new.ics");
        let empty = "<?xml version=\"1.0\"?><D:propertyupdate xmlns:D=\"DAV:\"><D:set><D:prop>\
                     <D:displayname>x</D:displayname></D:prop></D:set></D:propertyupdate>";
        let lock = "<?xml version=\"1.0\"?><D:lockinfo xmlns:D=\"DAV:\"><D:lockscope><D:exclusive/>\
                    </D:lockscope><D:locktype><D:write/></D:locktype></D:lockinfo>";
        let to = |path: &str| ("destination", format!("https://dav.example.test{path}"));
        let ask = async |method: &str, path: &str, body: &str| {
            let to = to(&new);
            let headers = [("content-type", "text/xml"), (to.0, to.1.as_str())];
            http(HOST, Some(self.login()), method, path, &headers, body).await
        };
        let calendar = event(9000);
        for (method, path, body) in [
            ("PUT", new.as_str(), calendar.as_str()),
            ("PUT", &own, &calendar),
            ("DELETE", &own, ""),
            ("DELETE", &format!("{CAL}default/"), ""),
            ("MOVE", &own, ""),
            ("COPY", &own, ""),
            ("LOCK", &own, lock),
            ("PROPPATCH", &format!("{CAL}default/"), empty),
            ("MKCALENDAR", &format!("{CAL}new/"), ""),
            ("MKCOL", &format!("{CARD}new/"), ""),
            ("DELETE", &format!("{CARD}default/0.vcf"), ""),
        ] {
            let a = ask(method, path, body).await;
            assert_eq!(a.status, 403, "{method} {path}: {}", a.body);
        }
        for path in [CAL, CARD] {
            let a = ask("PROPFIND", path, "").await;
            assert_eq!(a.status, 207, "{path}: {}", a.body);
            // From nowhere else.
            let login = Some(self.login());
            let a = http(CLIENT, login, "PROPFIND", path, &[], "").await;
            assert!(a.status.is_client_error(), "{path}: {}", a.status);
            let theirs = path.replace("lena%40g.example", &other.address.replace('@', "%40"));
            let a = ask("PROPFIND", &theirs, "").await;
            assert!(matches!(a.status.as_u16(), 403 | 404), "{}", a.status);
        }
        let files = ask("PROPFIND", "/dav/file/lena%40g.example/", "").await;
        assert_eq!(files.status, 404, "{}", files.body);
        assert_eq!(ask("GET", &own, "").await.status, 200);
        assert_eq!(ask("GET", &new, "").await.status, 404);
    }
}

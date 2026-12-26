use super::*;

const ME: &str = "alice@example.com";

#[test]
fn an_href_is_a_place_of_the_mailbox_or_none() {
    use Place::*;
    let of = |href| place(Kind::Calendars, ME, href);
    for (href, is) in [
        ("/dav/cal/alice%40example.com/", Home),
        ("/dav/cal/alice@example.com", Home),
        ("/dav/cal/Alice%40Example.com/work/", Collection("work")),
        ("/dav/cal/alice%40example.com/a%20b", Collection("a%20b")),
        (
            "/dav/cal/alice%40example.com/work/1@x,%C3%BC.ics",
            Item("work", "1@x,%C3%BC.ics"),
        ),
        // What only looks like a way out.
        ("/dav/cal/alice%40example.com/..a/...", Item("..a", "...")),
        (
            "/dav/cal/alice%40example.com/a/%252e%252e",
            Item("a", "%252e%252e"),
        ),
        ("/dav/cal/bob%40example.com/default/", Elsewhere),
        ("/dav/cal/_12/default/1.ics", Elsewhere),
    ] {
        assert_eq!(of(href), Some(is), "{href}");
    }
    let long = format!("/dav/cal/alice%40example.com/{}/", "a".repeat(MAX_NAME + 1));
    for href in [
        "",
        "/",
        "/dav/cal/",
        "/dav/card/alice%40example.com/work/",
        "/dav/file/alice%40example.com/work/",
        "/dav/pal/alice%40example.com/",
        "dav/cal/alice%40example.com/work/",
        "//evil.example/dav/cal/alice%40example.com/work/",
        "http://localhost/dav/cal/alice%40example.com/work/",
        "/dav/cal/../cal/alice%40example.com/",
        "/dav/cal//alice%40example.com/work/",
        "/dav/cal/alice%40example.com//",
        "/dav/cal/alice%40example.com//1.ics",
        "/dav/cal/alice%40example.com/./",
        "/dav/cal/alice%40example.com/../",
        "/dav/cal/alice%40example.com/%2e%2E/",
        "/dav/cal/alice%40example.com/work/.%2e",
        "/dav/cal/alice%40example.com/work/a%2Fb",
        "/dav/cal/alice%40example.com/work/a%00",
        "/dav/cal/alice%40example.com/work/a%0d%0a",
        "/dav/cal/alice%40example.com/work/a%2",
        "/dav/cal/alice%40example.com/work/a%zz",
        "/dav/cal/alice%40example.com/work/a?b",
        "/dav/cal/alice%40example.com/work/a#b",
        "/dav/cal/alice%40example.com/work/a\\b",
        "/dav/cal/alice%40example.com/work/a b",
        "/dav/cal/alice%40example.com/work/ü",
        "/dav/cal/alice%40example.com/work/a\r\nx: y",
        "/dav/cal/alice%40example.com/work/deep/1.ics",
        &long,
    ] {
        assert_eq!(of(href), None, "{href}");
    }
}

#[test]
fn a_place_is_its_own() {
    let mut all = std::collections::HashSet::new();
    for kind in [Kind::Calendars, Kind::Contacts] {
        for collection in [1, 2, 256] {
            for name in ["a", "b", ""] {
                assert!(all.insert(item(kind, collection, name)));
            }
        }
    }
}

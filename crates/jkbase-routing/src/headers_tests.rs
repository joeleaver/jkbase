use super::*;
use jkbase_common::config::{MAX_HEADER_PATHS, MAX_HEADERS, ProjectConfig};

const COOP: &str = "cross-origin-opener-policy";
const COEP: &str = "cross-origin-embedder-policy";

/// The rules of a `[sites.s.headers]` table.
fn rules(toml: &str) -> Result<HeaderRules, String> {
    let cfg = ProjectConfig::parse(&format!(
        "[sites.s]\npublic = \"p\"\n[sites.s.headers]\n{toml}"
    ))
    .map_err(|e| e.to_string())?;
    HeaderRules::new(&cfg.sites["s"].headers)
}

#[test]
fn the_most_specific_rule_wins_per_header() {
    let r = rules(
        r#"
        "Cross-Origin-Opener-Policy" = "same-origin"
        "X-From" = "site"
        [sites.s.headers."/a/*"]
        "x-from" = "a"
        "X-A" = "1"
        [sites.s.headers."/a/b/*"]
        "X-From" = "ab-folder"
        [sites.s.headers."/a/b"]
        "X-From" = "ab"
        [sites.s.headers."/"]
        "X-From" = "root"
        "#,
    )
    .unwrap();
    let from = |path: &str| {
        let got = r.for_path(path);
        assert!(got.contains(&(COOP, "same-origin")), "{path}: {got:?}");
        assert_eq!(got.iter().filter(|(n, _)| *n == "x-from").count(), 1);
        let v = got.iter().find(|(n, _)| *n == "x-from").unwrap().1;
        (v.to_string(), got.iter().any(|(n, _)| *n == "x-a"))
    };
    for (path, value, in_a) in [
        ("/", "root", false),
        ("", "root", false),
        ("/index.html", "site", false),
        ("/a", "a", true),
        ("/a/", "a", true),
        ("/a/x/y", "a", true),
        ("/ab", "site", false),
        ("/a/b", "ab", true),
        ("/a/b/", "ab", true),
        ("/a/b/c", "ab-folder", true),
        // Another spelling of the same file gets the same headers.
        ("//a///b/c", "ab-folder", true),
        ("/%61/%62/c", "ab-folder", true),
        // `%2F` isn't a separator, and a malformed path (an SPA route) is taken as written.
        ("/a%2Fb/c", "site", false),
        ("/a/100%", "a", true),
    ] {
        assert_eq!(from(path), (value.to_string(), in_a), "{path}");
    }
}

#[test]
fn no_headers_add_nothing_and_a_folder_rule_can_be_the_whole_site() {
    assert!(HeaderRules::default().for_path("/x").is_empty());
    assert_eq!(rules("").unwrap(), HeaderRules::default());
    let r = rules("[sites.s.headers.\"/*\"]\nX-A = \"1\"\n").unwrap();
    assert_eq!(r.for_path("/"), [("x-a", "1")]);
    assert_eq!(r.for_path("/deep/er"), [("x-a", "1")]);
    let r = rules("[sites.s.headers.\"/my café/x y.js\"]\nX-A = \"1\"\n").unwrap();
    assert_eq!(r.for_path("/my%20caf%C3%A9/x%20y.js"), [("x-a", "1")]);
}

#[test]
fn reserved_headers_are_refused_by_name_in_any_case_and_at_any_path() {
    for name in [
        "Content-Length",
        "Content-Encoding",
        "Content-Type",
        "Content-Range",
        "Accept-Ranges",
        "Location",
        "Date",
        "Cache-Control",
        "Expires",
        "Pragma",
        "Age",
        "Vary",
        "ETag",
        "Last-Modified",
        "Set-Cookie",
        "Set-Cookie2",
        "Connection",
        "Keep-Alive",
        "TE",
        "Trailer",
        "Transfer-Encoding",
        "Upgrade",
        "Proxy-Authenticate",
        "Proxy-Authorization",
        "Proxy-Connection",
        "Strict-Transport-Security",
        "Alt-Svc",
        "Clear-Site-Data",
        "X-Jkbase-Site",
        "x-jkbase-send-object",
        "CDN-Cache-Control",
        "Surrogate-Control",
    ] {
        for name in [name.to_string(), name.to_uppercase()] {
            for toml in [
                format!("{name:?} = \"x\""),
                format!("[sites.s.headers.\"/a\"]\n{name:?} = \"x\""),
            ] {
                let why = rules(&toml).unwrap_err();
                assert!(why.contains(&name) && why.contains("can't be set"), "{why}");
            }
        }
    }
    for name in [
        COOP,
        COEP,
        "Cross-Origin-Resource-Policy",
        "Content-Security-Policy",
        "X-Frame-Options",
        "X-Content-Type-Options",
        "Access-Control-Allow-Origin",
        "Permissions-Policy",
        "X-Robots-Tag",
    ] {
        assert!(rules(&format!("{name:?} = \"x\"")).is_ok(), "{name}");
    }
}

#[test]
fn nothing_can_inject_a_header_or_differ_on_the_wire() {
    for value in [
        "",
        " x",
        "x ",
        "a\\r\\nSet-Cookie: a=b",
        "a\\nb",
        "a\\u0000",
        "a\\tb",
        "é",
        "\\u007f",
    ] {
        let why = rules(&format!("X-A = \"{value}\"")).unwrap_err();
        assert!(why.contains("X-A"), "{value:?}: {why}");
    }
    for name in ["", "X A", "X:A", "X\\r\\nY", ":status", "é", "X-A\\u0000"] {
        let why = rules(&format!("\"{name}\" = \"x\"")).unwrap_err();
        assert!(why.contains("not a header name"), "{name:?}: {why}");
    }
    assert!(rules(&format!("{} = \"x\"", "a".repeat(129))).is_err());
}

#[test]
fn paths_are_plain_and_unique() {
    for path in [
        "/a/../b", "/./a", "/a//b", "//", "/*/x", "/a*", "/a/*.js", "/a%20b", "/a?x=1", "/a#b",
        "/a\\\\b", "/a\\nb",
    ] {
        let why = rules(&format!("[sites.s.headers.\"{path}\"]\nX-A = \"1\"")).unwrap_err();
        assert!(why.contains("path"), "{path}: {why}");
    }
    let why = rules("[sites.s.headers.\"/a\"]\nX-A=\"1\"\n[sites.s.headers.\"/a/\"]\nX-A=\"2\"")
        .unwrap_err();
    assert!(why.contains("twice"), "{why}");
    let why = rules("X-A = \"1\"\nx-a = \"2\"").unwrap_err();
    assert!(why.contains("\"x-a\" is given twice"), "{why}");
    // A path with a value, a header with a table, and a value that isn't a string.
    assert!(
        rules("\"/a\" = \"x\"")
            .unwrap_err()
            .contains("needs a table")
    );
    assert!(
        rules("[sites.s.headers.a]\nX-A = \"1\"")
            .unwrap_err()
            .contains("starting with")
    );
    assert!(
        rules("X-A = 1")
            .unwrap_err()
            .contains("a header value (a string)")
    );
    for date in ["\"/a\" = 1979-05-27", "X-A = 1979-05-27"] {
        assert!(rules(date).unwrap_err().contains("a date"), "{date}");
    }
    let whole = "[sites.s]\npublic = \"p\"\nheaders = 1979-05-27";
    let why = ProjectConfig::parse(whole).unwrap_err().to_string();
    assert!(why.contains("a date"), "{why}");
}

#[test]
fn number_and_size_are_bounded_over_the_whole_site() {
    let many = |n: usize| {
        (0..n)
            .map(|i| format!("X-{i} = \"1\"\n"))
            .collect::<String>()
    };
    assert_eq!(
        rules(&many(MAX_HEADERS)).unwrap().for_path("/").len(),
        MAX_HEADERS
    );
    assert!(
        rules(&many(MAX_HEADERS + 1))
            .unwrap_err()
            .contains("more than the 64 headers")
    );
    // One in the site's table and the rest under a path still add up.
    let split = format!("Y = \"1\"\n[sites.s.headers.\"/a\"]\n{}", many(MAX_HEADERS));
    assert!(rules(&split).unwrap_err().contains("64 headers"));
    let under_a_path = format!("[sites.s.headers.\"/a\"]\n{}", many(MAX_HEADERS + 1));
    assert!(rules(&under_a_path).unwrap_err().contains("64 headers"));

    let paths = |n: usize| {
        (0..n)
            .map(|i| format!("[sites.s.headers.\"/{i}\"]\n"))
            .collect::<String>()
    };
    assert!(rules(&paths(MAX_HEADER_PATHS)).is_ok());
    assert!(
        rules(&paths(MAX_HEADER_PATHS + 1))
            .unwrap_err()
            .contains("more than the 32 paths")
    );

    let sized = |n: usize| format!("X-A = \"{}\"", "v".repeat(n - 3));
    assert!(rules(&sized(MAX_HEADER_BYTES)).is_ok());
    assert!(
        rules(&sized(MAX_HEADER_BYTES + 1))
            .unwrap_err()
            .contains("bytes in all")
    );
}

/// Reading stops at the first header or path too many: what follows here isn't JSON, which only
/// a reader that went on would notice. Repeated keys can't hide any from the count.
#[test]
fn reading_stops_at_the_first_too_many_or_repeated() {
    let read = |json: &str| {
        serde_json::from_str::<HeadersConfig>(json)
            .unwrap_err()
            .to_string()
    };
    let headers: String = (0..=MAX_HEADERS)
        .map(|i| format!(r#""X-{i}":"1","#))
        .collect();
    for json in [format!("{{{headers} !"), format!(r#"{{"/a":{{{headers} !"#)] {
        let why = read(&json);
        assert!(why.contains("64 headers"), "{why}");
    }
    let paths: String = (0..=MAX_HEADER_PATHS)
        .map(|i| format!(r#""/{i}":{{}},"#))
        .collect();
    let why = read(&format!("{{{paths} !"));
    assert!(why.contains("32 paths"), "{why}");
    for json in [
        r#"{"X-A":"1","X-A":"1", !"#,
        r#"{"/a":{"X-A":"1","X-A":"1", !"#,
        r#"{"/a":{"X-A":"1"},"/a":{"X-A":"1"}, !"#,
    ] {
        let why = read(json);
        assert!(why.contains("given twice"), "{json}: {why}");
    }
}

use super::*;
use std::os::unix::ffi::OsStrExt;

/// A site tree: each entry is a path under the root and what it is. A folder is implied by
/// any entry beneath it. Anything else is missing.
struct Tree(&'static [(&'static str, Found)]);

impl Tree {
    fn probe(&self, path: &SitePath) -> Found {
        let joined: Vec<u8> = path
            .segments()
            .map(|s| s.as_bytes())
            .collect::<Vec<_>>()
            .join(&b'/');
        let joined = String::from_utf8_lossy(&joined).into_owned();
        if let Some((_, found)) = self.0.iter().find(|(p, _)| *p == joined) {
            return *found;
        }
        let dir = format!("{joined}/");
        if joined.is_empty() || self.0.iter().any(|(p, _)| p.starts_with(&dir)) {
            return Found::Dir;
        }
        Found::Missing
    }

    /// Drive a walk to its answer, returning it and every path probed.
    fn walk(&self, rest: &str, client: &str, spa: bool) -> (StaticAnswer, Vec<String>) {
        let (mut walk, mut step) = StaticWalk::new(rest, client, spa);
        let mut probes = Vec::new();
        loop {
            match step {
                Step::Probe(path) => {
                    probes.push(
                        path.segments()
                            .map(|s| s.to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/"),
                    );
                    assert!(probes.len() <= 8, "walk did not end: {probes:?}");
                    step = walk.found(self.probe(&path));
                }
                Step::Answer(answer) => return (answer, probes),
            }
        }
    }

    fn answer(&self, rest: &str, spa: bool) -> StaticAnswer {
        self.walk(rest, rest, spa).0
    }
}

fn sp(path: &str) -> SitePath {
    SitePath::parse(path).unwrap()
}

const SITE: Tree = Tree(&[
    ("index.html", Found::File),
    ("app.js", Found::File),
    ("docs/index.htm", Found::File),
    ("legacy/index.shtml", Found::File),
    ("empty/readme.md", Found::File),
    ("My Photos/a.jpg", Found::File),
    ("link", Found::Unsure),
]);

#[test]
fn files_folders_and_the_spa_fallback() {
    use StaticAnswer::*;
    for (rest, spa, want) in [
        ("/app.js", false, File(sp("app.js"))),
        ("/", false, FolderIndex(sp("index.html"))),
        ("", false, FolderIndex(sp("index.html"))),
        ("/docs/", false, FolderIndex(sp("docs/index.htm"))),
        ("/docs", false, FolderRedirect),
        ("/legacy/", false, FolderIndex(sp("legacy/index.shtml"))),
        ("/My%20Photos/a.jpg", false, File(sp("My Photos/a.jpg"))),
        // `file/` is not the file.
        ("/app.js/", false, NotFound),
        // A folder without an index: 404, or the SPA page.
        ("/empty/", false, NotFound),
        ("/empty/", true, SpaIndex(sp("index.html"))),
        // A route-like path gets the SPA page; a missing asset does not.
        ("/settings/profile", true, SpaIndex(sp("index.html"))),
        ("/settings/profile", false, NotFound),
        ("/missing-8f3a2b1c.wasm", true, NotFound),
        ("/old.JS", true, NotFound),
        ("/app%2Ejs", true, File(sp("app.js"))),
        ("/gone%2Ejs", true, NotFound),
        ("/page.html", true, SpaIndex(sp("index.html"))),
    ] {
        assert_eq!(SITE.answer(rest, spa), want, "{rest} spa={spa}");
    }
}

/// The folder test is the CLIENT's path: a mounted site's root arrives as `""` from `/play`
/// (redirect to `/play/`) and as `/` from `/play/` (its index).
#[test]
fn the_folder_form_is_the_clients() {
    assert_eq!(
        SITE.walk("", "/play", false).0,
        StaticAnswer::FolderRedirect
    );
    assert_eq!(
        SITE.walk("/", "/play/", false).0,
        StaticAnswer::FolderIndex(sp("index.html"))
    );
    assert_eq!(
        SITE.walk("", "", false).0,
        StaticAnswer::FolderIndex(sp("index.html")),
        "an empty (authority-form) path names the root itself"
    );
    assert_eq!(folder_location("/play", None), "./play/");
    assert_eq!(
        folder_location("/a/My%20Dir", Some("x=1")),
        "./My%20Dir/?x=1"
    );
}

/// Hostile paths never produce a probe outside the root: dot segments end the walk before
/// any probe, and a malformed escape probes only the root's own index files.
#[test]
fn hostile_paths_never_probe_outside_the_root() {
    for (rest, spa, want) in [
        ("/..", false, StaticAnswer::NotFound),
        ("/../etc/passwd", true, StaticAnswer::NotFound),
        ("/a/../../b", true, StaticAnswer::NotFound),
        ("/%2e%2e/_servers/web.json", true, StaticAnswer::NotFound),
        ("/.%2E/x", false, StaticAnswer::NotFound),
        ("/./index.html", false, StaticAnswer::NotFound),
    ] {
        let (answer, probes) = SITE.walk(rest, rest, spa);
        assert_eq!(answer, want, "{rest}");
        assert!(probes.is_empty(), "{rest} probed {probes:?}");
    }
    for rest in [
        "/..%2Fetc%2Fpasswd",
        "/%2e%2e%2f_servers",
        "/index.html%00.png",
        "/a%2Fb",
        "/%",
        "/a%zz",
    ] {
        let (answer, probes) = SITE.walk(rest, rest, false);
        assert_eq!(answer, StaticAnswer::BadRequest, "{rest}");
        assert!(probes.is_empty(), "{rest} probed {probes:?}");
        // On an SPA site the malformed path may be a client route: the root's index, and
        // nothing else, is looked at.
        let (answer, probes) = SITE.walk(rest, rest, true);
        let probes: Vec<&str> = probes.iter().map(String::as_str).collect();
        if rest.ends_with(".png") {
            assert_eq!(answer, StaticAnswer::BadRequest, "{rest}");
            assert!(probes.is_empty(), "{rest}");
        } else {
            assert_eq!(answer, StaticAnswer::SpaIndex(sp("index.html")), "{rest}");
            assert_eq!(probes, ["index.html"], "{rest}");
        }
    }
    // Whatever is probed is a plain relative path: no empty, `.`, `..`, `/` or NUL segment.
    for rest in ["//a///b/", "/%5C..%5C..", "/~root/.ssh", "/C:", "/a%e9"] {
        for spa in [false, true] {
            let (mut walk, mut step) = StaticWalk::new(rest, rest, spa);
            while let Step::Probe(path) = step {
                for seg in path.segments() {
                    let b = seg.as_bytes();
                    assert!(!b.is_empty() && b != b"." && b != b"..", "{rest}: {seg:?}");
                    assert!(!b.contains(&b'/') && !b.contains(&0), "{rest}: {seg:?}");
                }
                step = walk.found(Found::Missing);
            }
        }
    }
}

/// A probe the caller cannot vouch for hands the whole request to the VM, wherever in the
/// walk it comes.
#[test]
fn an_unsure_probe_leaves_it_to_the_vm() {
    assert_eq!(SITE.answer("/link", false), StaticAnswer::Vm);
    assert_eq!(SITE.answer("/link", true), StaticAnswer::Vm);
    let tree = Tree(&[("index.html", Found::Unsure)]);
    assert_eq!(tree.answer("/route", true), StaticAnswer::Vm);
    assert_eq!(tree.answer("/", false), StaticAnswer::Vm);
}

#[test]
fn index_files_are_tried_in_order() {
    let tree = Tree(&[
        ("d/index.htm", Found::File),
        ("d/index.shtml", Found::File),
        ("index.shtml", Found::File),
    ]);
    let (answer, probes) = tree.walk("/d/", "/d/", false);
    assert_eq!(answer, StaticAnswer::FolderIndex(sp("d/index.htm")));
    assert_eq!(probes, ["d", "d/index.html", "d/index.htm"]);
    let (answer, probes) = tree.walk("/x", "/x", true);
    assert_eq!(answer, StaticAnswer::SpaIndex(sp("index.shtml")));
    assert_eq!(probes, ["x", "index.html", "index.htm", "index.shtml"]);
}

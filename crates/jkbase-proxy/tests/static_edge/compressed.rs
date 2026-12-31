//! Compressed copies: made by the real maker and its confined child, asked for over HTTP.

use super::*;
use jkbase_proxy::edge::{CopiesHost, Maker, Program, Room};
use std::path::Path;

/// Text that shrinks, different for each `seed`.
fn text(seed: &str) -> Vec<u8> {
    (0..2000)
        .fold(String::new(), |all, i| all + &format!("{seed} line {i}\n"))
        .into_bytes()
}

/// One account with `room` bytes for [`PROJECT`], and any number for its others.
struct Account {
    room: u64,
}

impl CopiesHost for Account {
    fn owner(&self, _: &str) -> anyhow::Result<String> {
        Ok("someone".into())
    }

    fn room(&self, project: &str) -> anyhow::Result<Room> {
        Ok(Room {
            bytes: if project == PROJECT {
                self.room
            } else {
                u64::MAX
            },
            disk_full: false,
        })
    }
}

/// Make every copy there is to make.
fn make(s: &Setup, room: u64) {
    let program = Program {
        path: env!("CARGO_BIN_EXE_jkbase-compress-static").into(),
        args: Vec::new(),
        cgroup: None,
    };
    let host = Box::new(Account { room });
    let mut maker = Maker::new(&s.edge, &s.hosting, program, host).unwrap();
    while maker.round() {}
}

fn copies(project: &Path) -> Vec<PathBuf> {
    let files = std::fs::read_dir(project.join("compressed")).unwrap();
    (files.map(|f| f.unwrap().path()))
        .filter(|p| p.extension().is_some_and(|e| e == "br" || e == "gz"))
        .collect()
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
    })
}

struct Got {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Got {
    fn header(&self, name: &str) -> Option<String> {
        header(&self.head, name)
    }

    fn etag(&self) -> String {
        self.header("etag").unwrap()
    }

    /// The body as the browser has it in the end.
    fn decoded(&self) -> Vec<u8> {
        use std::io::Read;
        let mut out = Vec::new();
        match self.header("content-encoding").as_deref() {
            Some("br") => brotli::Decompressor::new(&self.body[..], 4096).read_to_end(&mut out),
            Some("gzip") => flate2::read::GzDecoder::new(&self.body[..]).read_to_end(&mut out),
            None => return self.body.clone(),
            other => panic!("{other:?}"),
        }
        .unwrap();
        out
    }
}

async fn ask(s: &Setup, method: &str, path: &str, headers: &[(&str, &str)]) -> Got {
    let lines: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let (head, body) = send_raw(s.proxy_port, method, path, &lines).await;
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    Got { status, head, body }
}

const BR: (&str, &str) = ("Accept-Encoding", "gzip, br");

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_gets_the_copy_it_accepts() {
    let s = setup("copies", EdgeMode::Serve, &[], true).await;
    let app = text("app");
    let t = tree(&s.hosting, 1);
    std::fs::write(t.join("app.js"), &app).unwrap();
    std::fs::write(t.join("photo.png"), &app).unwrap();
    serve_entry(&s.served, 1);

    // Until there is a copy: the file, and no cache may keep it for everyone.
    let got = ask(&s, "GET", "/app.js", &[BR]).await;
    assert_eq!((got.header("content-encoding"), &got.body), (None, &app));
    assert_eq!(got.header("vary").as_deref(), Some("Accept-Encoding"));

    make(&s, u64::MAX);
    s.edge.meter().drain();
    let br = ask(&s, "GET", "/app.js", &[BR]).await;
    assert_eq!(br.header("content-encoding").as_deref(), Some("br"));
    assert_eq!(br.decoded(), app);
    assert!(br.body.len() < app.len() / 4);
    let (_, sent) = s.edge.meter().drain()[PROJECT];
    assert!(
        sent < app.len() as u64 / 2,
        "the bytes sent are counted: {sent}"
    );
    let gz = ask(&s, "GET", "/app.js", &[("Accept-Encoding", "br;q=0, gzip")]).await;
    assert_eq!(gz.header("content-encoding").as_deref(), Some("gzip"));
    assert_eq!(gz.decoded(), app);
    let plain = ask(&s, "GET", "/app.js", &[]).await;
    assert_eq!(
        (plain.header("content-encoding"), &plain.body),
        (None, &app)
    );
    for got in [&br, &gz, &plain] {
        assert_eq!(got.header("vary").as_deref(), Some("Accept-Encoding"));
        assert_eq!(got.header("content-type"), plain.header("content-type"));
    }
    assert!(br.etag() != gz.etag() && br.etag() != plain.etag() && gz.etag() != plain.etag());
    let png = ask(&s, "GET", "/photo.png", &[BR]).await;
    assert_eq!(
        (png.header("vary"), png.header("content-encoding")),
        (None, None)
    );

    // HEAD and 304 say what GET says.
    let head = ask(&s, "HEAD", "/app.js", &[BR]).await;
    assert!(head.body.is_empty());
    for name in [
        "content-length",
        "content-encoding",
        "etag",
        "vary",
        "cache-control",
    ] {
        assert_eq!(head.header(name), br.header(name), "{name}");
    }
    let etag = br.etag();
    let same = ask(&s, "GET", "/app.js", &[BR, ("If-None-Match", &etag)]).await;
    assert_eq!((same.status, same.etag()), (304, etag.clone()));
    assert_eq!(same.header("vary").as_deref(), Some("Accept-Encoding"));
    assert_eq!(same.header("content-encoding"), None);
    // Who has the file as it is keeps it, by its tag or its date.
    let date = plain.header("last-modified").unwrap();
    for held in [("If-None-Match", plain.etag()), ("If-Modified-Since", date)] {
        let kept = ask(&s, "GET", "/app.js", &[BR, (held.0, &held.1)]).await;
        assert_eq!((kept.status, kept.etag()), (304, plain.etag()));
    }
    let other = ask(&s, "GET", "/app.js", &[("If-None-Match", &etag)]).await;
    assert_eq!(
        (other.status, &other.body),
        (200, &app),
        "another encoding's"
    );

    // Parts are of the file as it is, and never go to one who holds a compressed one.
    let range = ("Range", "bytes=100-199");
    let part = ask(&s, "GET", "/app.js", &[BR, range]).await;
    assert_eq!((part.status, &part.body[..]), (206, &app[100..200]));
    assert_eq!(
        (part.etag(), part.header("content-encoding")),
        (plain.etag(), None)
    );
    let of_plain = ask(
        &s,
        "GET",
        "/app.js",
        &[BR, range, ("If-Range", &plain.etag())],
    )
    .await;
    assert_eq!((of_plain.status, &of_plain.body[..]), (206, &app[100..200]));
    let of_copy = ask(&s, "GET", "/app.js", &[BR, range, ("If-Range", &etag)]).await;
    assert_eq!((of_copy.status, of_copy.decoded()), (200, app.clone()));
    // Nor is there a date to ask with.
    assert_eq!(
        (br.header("last-modified"), br.header("accept-ranges")),
        (None, None)
    );

    // The operator's switch: files as they are, at once.
    let mut settings = SwitchSettings {
        uncompressed: true,
        ..Default::default()
    };
    s.switch.sync(|| Ok::<_, ()>(settings.clone())).unwrap();
    let off = ask(&s, "GET", "/app.js", &[BR]).await;
    assert_eq!((off.header("vary"), &off.body), (None, &app));
    settings.uncompressed = false;
    s.switch.sync(|| Ok::<_, ()>(settings.clone())).unwrap();

    // A copy that isn't whole, then none.
    for copy in copies(&s.hosting.join(PROJECT)) {
        if copy.extension().unwrap() == "br" {
            std::fs::write(copy, "half").unwrap();
        } else {
            std::fs::remove_file(copy).unwrap();
        }
    }
    let got = ask(&s, "GET", "/app.js", &[BR]).await;
    assert_eq!((got.status, got.header("content-encoding")), (200, None));
    assert_eq!(
        (&got.body, got.header("etag")),
        (&app, plain.header("etag"))
    );
    // Made again at the next look.
    make(&s, u64::MAX);
    assert_eq!(ask(&s, "GET", "/app.js", &[BR]).await.body, br.body);
    assert_eq!(s.vm.hits.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_stay_in_their_project_and_go_when_unused() {
    let s = setup("own-copies", EdgeMode::Serve, &[], true).await;
    let (kept, gone, new) = (text("kept"), text("gone"), text("new"));
    // Another project with the very same file, and its copies.
    let other = s.hosting.join("other");
    std::fs::create_dir_all(other.join("deployments/v1")).unwrap();
    std::fs::write(other.join("deployments/v1/app.js"), &kept).unwrap();
    let entry = ServedDeployment {
        deployment_id: "o".repeat(32),
        version: 1,
        activated_at: 1_700_000_000,
    };
    s.served.sync::<()>("other", || Ok(Some(entry))).unwrap();
    make(&s, u64::MAX);
    assert_eq!(copies(&other).len(), 2);

    let t = tree(&s.hosting, 1);
    std::fs::write(t.join("app.js"), &kept).unwrap();
    std::fs::write(t.join("old.js"), &gone).unwrap();
    std::os::unix::fs::symlink("../../../other/deployments/v1/app.js", t.join("theirs.js"))
        .unwrap();
    serve_entry(&s.served, 1);
    let mine = s.hosting.join(PROJECT);
    // No room in its quota: none for it, though the other has them.
    make(&s, 0);
    assert!(copies(&mine).is_empty());
    let got = ask(&s, "GET", "/app.js", &[BR]).await;
    assert_eq!((got.header("content-encoding"), &got.body), (None, &kept));

    make(&s, u64::MAX);
    assert_eq!(
        copies(&mine).len(),
        4,
        "a link out of the project is no file of it"
    );
    let first = ask(&s, "GET", "/app.js", &[BR]).await;
    assert_eq!(first.header("content-encoding").as_deref(), Some("br"));

    // The next version: the same file needs no new copy, and visitors keep what they have.
    let made = |p: &Path| {
        use std::os::unix::fs::MetadataExt;
        let mut all: Vec<_> = (copies(p).iter())
            .map(|c| c.metadata().unwrap().ino())
            .collect();
        all.sort();
        all
    };
    let before = made(&mine);
    let t = tree(&s.hosting, 2);
    std::fs::write(t.join("app.js"), &kept).unwrap();
    std::fs::write(t.join("new.js"), &new).unwrap();
    serve_entry(&s.served, 2);
    make(&s, u64::MAX);
    let after = made(&mine);
    assert_eq!(after.len(), 6);
    assert!(before.iter().all(|c| after.contains(c)));
    assert_eq!(ask(&s, "GET", "/app.js", &[BR]).await.etag(), first.etag());

    // Version 1 is pruned.
    std::fs::remove_dir_all(mine.join("deployments/v1")).unwrap();
    make(&s, u64::MAX);
    assert_eq!(copies(&mine).len(), 4);
    assert_eq!(ask(&s, "GET", "/new.js", &[BR]).await.decoded(), new);

    // The project needs the storage itself.
    make(&s, 10);
    assert!(copies(&mine).is_empty());
    let got = ask(&s, "GET", "/app.js", &[BR]).await;
    assert_eq!((got.header("content-encoding"), &got.body), (None, &kept));
    assert_eq!(copies(&other).len(), 2, "the other keeps its own");
}

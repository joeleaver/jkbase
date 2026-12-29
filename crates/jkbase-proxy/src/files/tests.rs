mod cdn;

use super::*;
use http_body_util::BodyExt;
use hyper::header::HeaderMap;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize};

const HOST: &str = "app.files.example.test";
/// 2023-11-14T22:13:20Z
const MODIFIED: u64 = 1_700_000_000;

/// An object store of one project, `app`, and one bucket, `b`.
struct Shelf {
    dir: tempfile::TempDir,
    /// Key → the paths of its parts, and how long the index says they are.
    objects: Mutex<HashMap<String, Vec<(PathBuf, u64)>>>,
    public: Mutex<HashSet<String>>,
    cache_control: Mutex<Option<String>>,
    content_type: Mutex<String>,
    broken: AtomicBool,
    asked: AtomicUsize,
    /// Lookups wait.
    hang: AtomicBool,
    /// The names of the threads that asked.
    threads: Mutex<HashSet<String>>,
}

impl Shelf {
    fn put(&self, key: &str, parts: &[&[u8]]) {
        let n = self.objects.lock().unwrap().len();
        let part = |(i, bytes): (usize, &&[u8])| {
            let path = self.dir.path().join(format!("{n}-{i}"));
            std::fs::write(&path, bytes).unwrap();
            (path, bytes.len() as u64)
        };
        let parts = parts.iter().enumerate().map(part).collect();
        self.objects.lock().unwrap().insert(key.into(), parts);
        self.public.lock().unwrap().insert(key.into());
    }

    fn is_public(&self, key: &str) -> anyhow::Result<bool> {
        anyhow::ensure!(!self.broken.load(Ordering::SeqCst), "broken");
        Ok(self.public.lock().unwrap().contains(key))
    }

    fn on_which_thread(&self) {
        let name = format!("{:?}", std::thread::current().id());
        self.threads.lock().unwrap().insert(name);
    }

    fn close(&self, key: &str) {
        self.public.lock().unwrap().remove(key);
    }
}

impl PublicFiles for Shelf {
    fn open(&self, project: &str, bucket: &str, key: &str) -> anyhow::Result<Found> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.on_which_thread();
        // Not for ever: on the runtime's threads it would keep a failed test from ending.
        let until = Instant::now() + Duration::from_secs(3);
        while self.hang.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        if project != "app" && project != "plain" {
            return Ok(Found::NoProject);
        }
        if bucket != "b" || !self.is_public(key)? {
            return Ok(Found::Nothing);
        }
        let Some(parts) = self.objects.lock().unwrap().get(key).cloned() else {
            return Ok(Found::Nothing);
        };
        Ok(Found::File(PublicFile {
            size: parts.iter().map(|p| p.1).sum(),
            etag: "e1".into(),
            content_type: self.content_type.lock().unwrap().clone(),
            cache_control: self.cache_control.lock().unwrap().clone(),
            last_modified: MODIFIED,
            parts,
            pin: Box::new(()),
            map: [0; 32],
        }))
    }

    fn still_public(&self, _: &str, _: &str, key: &str, map: MapStamp) -> anyhow::Result<Still> {
        self.on_which_thread();
        let there = self.objects.lock().unwrap().contains_key(key);
        Ok(match there && self.is_public(key)? {
            true => Still::Public(map),
            false => Still::Gone,
        })
    }

    fn open_store(self: Arc<Self>, _: &str) -> Opening {
        unreachable!("always open")
    }
}

struct Rig {
    shelf: Arc<Shelf>,
    served: ServedDeployments,
    files: FilesAddress,
}

fn rig_with(change: impl FnOnce(&mut FilesConfig)) -> Rig {
    let shelf = Arc::new(Shelf {
        dir: tempfile::tempdir().unwrap(),
        objects: Mutex::default(),
        public: Mutex::default(),
        cache_control: Mutex::default(),
        content_type: Mutex::new("text/html".into()),
        broken: AtomicBool::default(),
        asked: AtomicUsize::default(),
        hang: AtomicBool::default(),
        threads: Mutex::default(),
    });
    let served = ServedDeployments::default();
    let mut cfg = FilesConfig::new("example.test");
    change(&mut cfg);
    Rig {
        files: FilesAddress::new(cfg, shelf.clone(), served.clone()).unwrap(),
        shelf,
        served,
    }
}

fn rig() -> Rig {
    rig_with(|_| {})
}

/// Status, headers and body; the error's text as the body if it broke off.
type Got = (u16, HeaderMap, Vec<u8>);

/// Each chunk is copied and dropped, as a connection does: the next one waits for that.
async fn read(resp: Response<ProxyBody>) -> Got {
    let (head, mut body) = resp.into_parts();
    let mut all = Vec::new();
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => all.extend_from_slice(&frame.into_data().unwrap()),
            Err(e) => {
                all = format!("BROKE OFF: {e}").into_bytes();
                break;
            }
        }
    }
    (head.status.as_u16(), head.headers, all)
}

impl Rig {
    async fn ask(
        &self,
        method: &str,
        host: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Response<ProxyBody> {
        let mut req = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        self.files.answer(host, &req.body(()).unwrap()).await
    }

    async fn get(&self, path: &str) -> Response<ProxyBody> {
        self.ask("GET", HOST, path, &[]).await
    }
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).map_or("", |v| v.to_str().unwrap())
}

fn assert_guarded(h: &HeaderMap) {
    for (name, value) in [
        ("content-security-policy", "sandbox"),
        ("x-content-type-options", "nosniff"),
        ("access-control-allow-origin", "*"),
        ("cross-origin-resource-policy", "cross-origin"),
        ("access-control-allow-credentials", ""),
        ("set-cookie", ""),
    ] {
        assert_eq!(header(h, name), value, "{name}");
    }
}

fn assert_refused((status, h, body): &Got, want: u16) {
    assert_eq!(*status, want, "{}", String::from_utf8_lossy(body));
    assert_guarded(h);
    assert_eq!(header(h, "cache-control"), "private, no-store");
    assert_eq!(header(h, "etag"), "");
}

#[tokio::test]
async fn whatever_is_not_a_public_file_gets_the_same_404() {
    let r = rig();
    r.shelf.put("open", &[b"x"]);
    r.shelf.put("closed", &[b"secret"]);
    r.shelf.close("closed");
    r.shelf.public.lock().unwrap().insert("missing".into());
    let mut all = Vec::new();
    for (host, path) in [
        (HOST, "/b/closed"),
        (HOST, "/b/missing"),
        (HOST, "/b/closed-and-missing"),
        (HOST, "/other/open"),
        (HOST, "/b/open/"),
        (HOST, "/b/"),
        (HOST, "/b"),
        (HOST, "/"),
        ("nobody.files.example.test", "/b/open"),
        ("x.app.files.example.test", "/b/open"),
        ("a_b.files.example.test", "/b/open"),
        (".files.example.test", "/b/open"),
    ] {
        let got = read(r.ask("GET", host, path, &[("range", "bytes=0-0")]).await).await;
        assert_refused(&got, 404);
        all.push(got);
    }
    assert!(all.iter().all(|got| *got == all[0]));
    assert!(r.files.owns(HOST) && r.files.owns("x.app.files.example.test"));
    assert!(!r.files.owns("files.example.test") && !r.files.owns("myfiles.example.test"));
}

#[tokio::test]
async fn refused_before_anything_is_looked_up() {
    let r = rig();
    r.shelf.put("k", &[b"x"]);
    for (method, path, want) in [
        ("POST", "/b/k", 405),
        ("PUT", "/b/k", 405),
        ("DELETE", "/b/k", 405),
        ("OPTIONS", "/b/k", 405),
        ("GET", "/b/k?", 400),
        ("GET", "/b/k?list-type=2", 400),
        ("GET", "/b/?prefix=k", 400),
        ("GET", "/b//k", 400),
        ("GET", "/b/x/../k", 400),
        ("GET", "/b/x/%2e%2e/k", 400),
        ("GET", "/b%2fk", 400),
        ("GET", "/b/%256b", 400),
    ] {
        let got = read(r.ask(method, HOST, path, &[]).await).await;
        assert_refused(&got, want);
        assert_eq!(header(&got.1, "allow") == "GET, HEAD", want == 405);
    }
    assert_eq!(r.shelf.asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_public_file_and_its_headers() {
    let r = rig();
    r.shelf.put("a/k 1", &[b"hello"]);
    let (status, h, body) = read(r.get("/b/a/k%201").await).await;
    assert_eq!((status, body.as_slice()), (200, &b"hello"[..]));
    assert_guarded(&h);
    for (name, value) in [
        ("content-type", "text/html"),
        ("content-length", "5"),
        ("etag", "\"e1\""),
        ("last-modified", "Tue, 14 Nov 2023 22:13:20 GMT"),
        ("accept-ranges", "bytes"),
        ("cache-control", DEFAULT),
    ] {
        assert_eq!(header(&h, name), value, "{name}");
    }

    let owners = "public, max-age=31536000, immutable";
    *r.shelf.cache_control.lock().unwrap() = Some(owners.into());
    let (status, mut again, body) = read(r.ask("HEAD", HOST, "/b/a/k%201", &[]).await).await;
    assert_eq!((status, body.len()), (200, 0));
    assert_eq!(header(&again, "cache-control"), owners);
    again.insert("cache-control", h["cache-control"].clone());
    assert_eq!(again, h, "HEAD has GET's headers");

    // Values that can't be sent as they are.
    *r.shelf.cache_control.lock().unwrap() = Some("a\r\nset-cookie: x=1".into());
    *r.shelf.content_type.lock().unwrap() = "text/html\nx".into();
    let (_, h, _) = read(r.get("/b/a/k%201").await).await;
    assert_guarded(&h);
    assert_eq!(header(&h, "cache-control"), DEFAULT);
    assert_eq!(header(&h, "content-type"), "application/octet-stream");
}

const DEFAULT: &str = "public, max-age=60";

#[tokio::test]
async fn ranges_and_conditions() {
    let r = rig();
    r.shelf.put("k", &[b"abc", b"", b"defg"]);
    r.shelf.put("empty", &[]);
    let date = "Tue, 14 Nov 2023 22:13:20 GMT";
    type Headers<'a> = &'a [(&'a str, &'a str)];
    let cases: &[(&str, Headers, u16, &str, &str)] = &[
        ("GET", &[("range", "bytes=2-3")], 206, "cd", "bytes 2-3/7"),
        ("GET", &[("range", "bytes=3-3")], 206, "d", "bytes 3-3/7"),
        ("GET", &[("range", "bytes=-2")], 206, "fg", "bytes 5-6/7"),
        ("GET", &[("range", "bytes=4-99")], 206, "efg", "bytes 4-6/7"),
        ("GET", &[("range", "bytes=7-")], 416, "", "bytes */7"),
        ("GET", &[("range", "lines=1-2")], 200, "abcdefg", ""),
        ("HEAD", &[("range", "bytes=2-3")], 200, "", ""),
        ("GET", &[("if-none-match", "\"e1\"")], 304, "", ""),
        ("GET", &[("if-none-match", "\"e2\"")], 200, "abcdefg", ""),
        ("GET", &[("if-modified-since", date)], 304, "", ""),
        (
            "GET",
            &[("range", "bytes=2-3"), ("if-range", "\"e1\"")],
            206,
            "cd",
            "bytes 2-3/7",
        ),
        // The rest of another version is never sent as the rest of this one.
        (
            "GET",
            &[("range", "bytes=2-3"), ("if-range", "\"e0\"")],
            200,
            "abcdefg",
            "",
        ),
        (
            "GET",
            &[("range", "bytes=2-3"), ("if-range", date)],
            200,
            "abcdefg",
            "",
        ),
    ];
    for (method, headers, status, body, range) in cases {
        let got = read(r.ask(method, HOST, "/b/k", headers).await).await;
        let text = String::from_utf8_lossy(&got.2).into_owned();
        assert_eq!((got.0, text.as_str()), (*status, *body), "{headers:?}");
        assert_eq!(header(&got.1, "content-range"), *range, "{headers:?}");
        assert_guarded(&got.1);
        match status {
            416 => assert_eq!(header(&got.1, "cache-control"), "private, no-store"),
            _ => assert_eq!(header(&got.1, "etag"), "\"e1\""),
        }
    }
    let (status, h, body) = read(r.get("/b/empty").await).await;
    assert_eq!(
        (status, header(&h, "content-length"), body.len()),
        (200, "0", 0)
    );
}

/// Several files of several chunks each, whole and from the middle.
#[tokio::test]
async fn a_large_file_in_parts_arrives_whole() {
    let r = rig();
    let all: Vec<u8> = (0..1_500_000u32).map(|n| (n % 251) as u8).collect();
    let parts = [&all[..700_001], &all[700_001..700_002], &all[700_002..]];
    r.shelf.put("k", &parts);
    let (status, _, body) = read(r.get("/b/k").await).await;
    assert!(status == 200 && body == all);
    let range = [("range", "bytes=700000-1200000")];
    let (status, _, body) = read(r.ask("GET", HOST, "/b/k", &range).await).await;
    assert!(status == 206 && body == all[700_000..=1_200_000]);
}

#[tokio::test]
async fn a_store_that_fails_serves_nothing() {
    let r = rig();
    r.shelf.put("k", &[b"whole"]);
    r.shelf.put("short", &[b"whole"]);
    let short = r.shelf.objects.lock().unwrap()["short"][0].0.clone();
    std::fs::write(short, b"who").unwrap();
    assert_refused(&read(r.get("/b/short").await).await, 503);
    r.shelf.broken.store(true, Ordering::SeqCst);
    let got = read(r.get("/b/k").await).await;
    assert_refused(&got, 503);
    assert_eq!(header(&got.1, "retry-after"), "5");
    assert_eq!(r.files.drain_stats().failed, 2);
}

#[tokio::test]
async fn a_flood_of_made_up_names_costs_only_its_own_project() {
    let r = rig_with(|c| (c.requests_per_sec, c.request_burst) = (0, 3));
    r.shelf.put("k", &[b"x"]);
    for path in ["/b/1", "/b/2", "/b/3"] {
        assert_refused(&read(r.get(path).await).await, 404);
    }
    let got = read(r.get("/b/k").await).await;
    assert_refused(&got, 429);
    assert_eq!(header(&got.1, "retry-after"), "5");
    let other = r.ask("GET", "other.files.example.test", "/b/k", &[]).await;
    assert_eq!(other.status(), 404);
    assert_eq!(r.shelf.asked.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn downloads_at_once_are_limited_and_freed() {
    let r = rig_with(|c| c.limits.bodies_per_project = 2);
    r.shelf.put("k", &[b"x"]);
    let (a, b) = (r.get("/b/k").await, r.get("/b/k").await);
    assert_refused(&read(r.get("/b/k").await).await, 503);
    drop(a);
    assert_eq!(read(r.get("/b/k").await).await.0, 200);
    assert_eq!(read(b).await.0, 200);
    assert_eq!(r.files.drain_stats().limited, 1);
}

#[tokio::test]
async fn a_limit_of_its_own_is_that_projects_alone() {
    let r = rig_with(|c| {
        (c.requests_per_sec, c.request_burst) = (0, 3);
        c.limits.bodies_per_project = 2;
    });
    r.shelf.put("k", &[b"x"]);
    let own = OwnLimits {
        requests_per_sec: Some(1),
        downloads: Some(3),
    };
    r.files.set_own_limits([("app".to_string(), own)]);
    for (host, downloads, requests) in [(HOST, 3, 10), ("plain.files.example.test", 2, 3)] {
        let mut running = Vec::new();
        for _ in 0..requests {
            running.push(r.ask("GET", host, "/b/k", &[]).await);
        }
        let of = |status| running.iter().filter(|got| got.status() == status).count();
        assert_eq!(
            (of(StatusCode::OK), of(StatusCode::TOO_MANY_REQUESTS)),
            (downloads, 0)
        );
        let got = r.ask("GET", host, "/b/k", &[]).await;
        assert_eq!(got.status(), StatusCode::TOO_MANY_REQUESTS, "{host}");
    }
}

/// A lookup that hangs: the visitor is told to come back, and the project's place stays taken.
#[tokio::test]
async fn a_lookup_that_hangs_ends_in_a_503() {
    let r = rig_with(|c| {
        c.lookup_wait = Duration::from_millis(50);
        c.limits.reads_per_project = 1;
    });
    r.shelf.put("k", &[b"x"]);
    r.shelf.hang.store(true, Ordering::SeqCst);
    assert_refused(&read(r.get("/b/k").await).await, 503);
    assert_refused(&read(r.get("/b/k").await).await, 503);
    assert_eq!(r.shelf.asked.load(Ordering::SeqCst), 1);
    r.shelf.hang.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(read(r.get("/b/k").await).await.0, 200);
}

/// Many projects' lookups at once, and the questions of running downloads: all on the address's own
/// few threads, a few of each project's at a time, and none for a project in debt to the disk.
#[tokio::test(flavor = "multi_thread")]
async fn lookups_have_a_few_threads_of_their_own_and_a_budget() {
    let r = Arc::new(rig_with(|c| {
        c.lookup_threads = 3;
        c.recheck = Duration::ZERO;
    }));
    r.shelf.put("k", &[&big()]);
    assert_eq!(read(r.get("/b/k").await).await.2.len(), 1 << 20);
    r.shelf.hang.store(true, Ordering::SeqCst);
    let mut all = tokio::task::JoinSet::new();
    for n in 0..200 {
        let r = r.clone();
        all.spawn(async move {
            let host = format!("p{}.files.example.test", n % 20);
            r.ask("GET", &host, "/b/k", &[]).await.status()
        });
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(r.shelf.asked.load(Ordering::SeqCst), 1 + 3);
    r.shelf.hang.store(false, Ordering::SeqCst);
    while let Some(got) = all.join_next().await {
        assert_eq!(got.unwrap(), 404);
    }
    assert!(r.shelf.threads.lock().unwrap().len() <= 3);

    let asked = r.shelf.asked.load(Ordering::SeqCst);
    r.files.inner.limits.project("app").debit(0, 1_000_000);
    let wait = tokio::time::timeout(Duration::from_millis(50), r.get("/b/k"));
    assert!(wait.await.is_err());
    assert_eq!(r.shelf.asked.load(Ordering::SeqCst), asked);
}

/// 1 MiB, so that a download is far from over after its first chunk.
fn big() -> Vec<u8> {
    vec![7; 1 << 20]
}

async fn first_chunk(resp: &mut Response<ProxyBody>) {
    let frame = resp.body_mut().frame().await.unwrap().unwrap();
    assert!(!frame.into_data().unwrap().is_empty());
}

fn assert_broke_off(got: Got, why: &str) {
    let text = String::from_utf8_lossy(&got.2).into_owned();
    assert_eq!(text, format!("BROKE OFF: {why}"));
}

#[tokio::test]
async fn over_quota_ends_downloads_and_refuses_everything_alike() {
    let r = rig();
    r.shelf.put("k", &[&big()]);
    let mut running = r.get("/b/k").await;
    first_chunk(&mut running).await;
    r.files.set_over_quota("app", true);
    assert_broke_off(
        read(running).await,
        "the project went over its bandwidth limit",
    );
    let there = read(r.get("/b/k").await).await;
    assert_refused(&there, 402);
    assert_eq!(there, read(r.get("/b/missing").await).await);
    r.files.set_over_quota("app", false);
    assert_eq!(read(r.get("/b/k").await).await.0, 200);
}

#[tokio::test]
async fn a_delete_ends_downloads_and_lookups() {
    let r = Arc::new(rig());
    r.shelf.put("k", &[&big()]);
    let mut running = r.get("/b/k").await;
    first_chunk(&mut running).await;
    r.served.end("app");
    assert_broke_off(read(running).await, "the project was deleted");

    r.shelf.hang.store(true, Ordering::SeqCst);
    let asked = r.shelf.asked.load(Ordering::SeqCst);
    let looking = tokio::spawn({
        let r = r.clone();
        async move { read(r.get("/b/k").await).await }
    });
    while r.shelf.asked.load(Ordering::SeqCst) == asked {
        tokio::task::yield_now().await;
    }
    r.served.end("app");
    r.shelf.hang.store(false, Ordering::SeqCst);
    assert_refused(&looking.await.unwrap(), 404);
}

#[tokio::test]
async fn a_download_ends_once_its_file_is_closed_or_deleted_or_nobody_can_tell() {
    let r = rig_with(|c| c.recheck = Duration::from_millis(30));
    r.shelf.put("k", &[&big()]);
    let wait = || tokio::time::sleep(Duration::from_millis(40));
    let mut running = r.get("/b/k").await;
    first_chunk(&mut running).await;
    wait().await;
    first_chunk(&mut running).await; // asked again, and still public
    r.shelf.close("k");
    wait().await;
    let gone = "the file is gone or no longer public";
    assert_broke_off(read(running).await, gone);

    r.shelf.public.lock().unwrap().insert("k".into());
    let mut running = r.get("/b/k").await;
    first_chunk(&mut running).await;
    r.shelf.put("k", &[b"overwritten"]);
    wait().await;
    first_chunk(&mut running).await;
    r.shelf.objects.lock().unwrap().remove("k");
    wait().await;
    assert_broke_off(read(running).await, gone);

    r.shelf.put("k", &[&big()]);
    let mut running = r.get("/b/k").await;
    first_chunk(&mut running).await;
    r.shelf.broken.store(true, Ordering::SeqCst);
    wait().await;
    assert_broke_off(read(running).await, "broken");
}

/// However long the map takes each time, a download goes on.
#[tokio::test]
async fn a_slow_map_does_not_stop_a_download() {
    let r = rig_with(|c| c.recheck = Duration::ZERO);
    r.shelf.put("k", &[&big()]);
    let got = tokio::time::timeout(Duration::from_secs(20), read(r.get("/b/k").await));
    assert_eq!(got.await.unwrap().2.len(), 1 << 20);
}

#[tokio::test]
async fn bytes_are_counted_for_projects_there_are() {
    let r = rig();
    r.shelf.put("k", &[&big()]);
    let mut running = r.get("/b/k").await;
    let (rx, tx) = r.files.meter().drain()["app"];
    assert!(rx > 10 && tx > 100, "the heads");
    first_chunk(&mut running).await;
    let sent = r.files.meter().drain()["app"].1;
    assert!(sent > 0 && sent < 1 << 20, "only what went out");
    drop(running);
    read(r.get("/b/missing").await).await;
    assert!(r.files.meter().drain()["app"].1 > 100, "a 404 counts");
    read(r.ask("GET", "nobody.files.example.test", "/b/k", &[]).await).await;
    assert!(r.files.meter().drain().is_empty());
}

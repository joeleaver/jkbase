//! The public files address through the proxy itself: whose names it takes, that no VM is woken,
//! many downloads at once, and visitors who don't take what they asked for.

use jkbase_proxy::files::{
    FilesAddress, FilesConfig, Found, MapStamp, Opening, PublicFile, PublicFiles, Slow, Still,
};
use jkbase_proxy::{
    ActivityTracker, DomainTarget, ProxyConfig, WakeCallback, new_domain_map, new_routing_table,
    serve,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

/// `app`'s one public file, `b/k`.
struct OneFile(PathBuf, u64);

impl PublicFiles for OneFile {
    fn open(&self, project: &str, bucket: &str, key: &str) -> anyhow::Result<Found> {
        let still = self.still_public(project, bucket, key, [0; 32])?;
        let Still::Public(map) = still else {
            return Ok(Found::Nothing);
        };
        Ok(Found::File(PublicFile {
            size: self.1,
            etag: "e".into(),
            content_type: "text/plain".into(),
            cache_control: None,
            last_modified: 0,
            parts: vec![(self.0.clone(), self.1)],
            pin: Box::new(()),
            map,
        }))
    }

    fn still_public(
        &self,
        project: &str,
        bucket: &str,
        key: &str,
        map: MapStamp,
    ) -> anyhow::Result<Still> {
        Ok(match (project, bucket, key) {
            ("app", "b", "k") => Still::Public(map),
            _ => Still::Gone,
        })
    }

    fn open_store(self: Arc<Self>, _: &str) -> Opening {
        unreachable!("always open")
    }
}

struct Setup {
    _dir: tempfile::TempDir,
    files: FilesAddress,
    port: u16,
    wakes: Arc<AtomicUsize>,
    activity: ActivityTracker,
}

/// `app` sleeps, and has the names `app.` and, from before they were reserved, `files.`.
async fn setup(size: usize, on: bool, change: impl FnOnce(&mut FilesConfig)) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    std::fs::write(&path, vec![b'x'; size]).unwrap();
    let mut cfg = FilesConfig::new("test.local");
    change(&mut cfg);
    let store = Arc::new(OneFile(path, size as u64));
    let files = FilesAddress::new(cfg, store, Default::default()).unwrap();
    let domains = new_domain_map();
    for label in ["app", "files"] {
        let target = DomainTarget {
            project_id: "app".into(),
            site: None,
            acme_delegation: None,
        };
        domains.write().await.insert(label.into(), target);
    }
    let wakes = Arc::new(AtomicUsize::new(0));
    let woken = wakes.clone();
    let wake: WakeCallback = Arc::new(move |_| {
        woken.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(jkbase_proxy::WakeError::Unavailable("no VM here".into())) })
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let activity = ActivityTracker::default();
    let cfg = ProxyConfig {
        http_port: port,
        https_port: None,
        platform_domain: "test.local".to_string(),
        cert_manager: None,
        api_addr: None,
        storage_addr: None,
        auth_addr: None,
        mail_addr: None,
        domains: Some(domains),
        activity_tracker: Some(activity.clone()),
        wake_callback: Some(wake),
        db_wake_callback: None,
        backend_port: 1,
        relay_idle_timeout: Duration::from_secs(600),
        max_concurrent_upgrades: 64,
        http_listener: Some(listener),
        https_listener: None,
        db_auth_callback: None,
        db_relay_registry: None,
        db_max_concurrent: 1024,
        db_preauth_max: 256,
        db_preauth_per_ip_max: 32,
        db_max_per_project: 64,
        static_edge: None,
        mail_setup: false,
        vm_ends: Default::default(),
        mail_dav: None,
        files: on.then(|| files.clone()),
    };
    tokio::spawn(async move {
        let _ = serve(cfg, new_routing_table(), Default::default()).await;
    });
    Setup {
        _dir: dir,
        files,
        port,
        wakes,
        activity,
    }
}

impl Setup {
    async fn ask(&self, host: &str, path: &str) -> TcpStream {
        let mut sock = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).await.unwrap();
        sock
    }

    /// The status and how many bytes of body came.
    async fn get(&self, host: &str, path: &str) -> (String, usize) {
        let mut all = Vec::new();
        let mut sock = self.ask(host, path).await;
        (timeout(Duration::from_secs(20), sock.read_to_end(&mut all)).await)
            .expect("timed out")
            .unwrap();
        let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let status = String::from_utf8_lossy(&all[9..12]).into_owned();
        (status, all.len() - end - 4)
    }
}

#[tokio::test]
async fn it_takes_the_names_below_files_and_wakes_nobody() {
    let s = setup(100, true, |_| {}).await;
    assert_eq!(
        s.get("app.files.test.local", "/b/k").await,
        ("200".into(), 100)
    );
    assert_eq!(s.get("APP.Files.test.local.:80", "/b/k").await.0, "200");
    for (host, path) in [
        ("app.files.test.local", "/b/other"),
        ("app.files.test.local", "/"),
        ("nobody.files.test.local", "/b/k"),
        ("x.app.files.test.local", "/b/k"),
        ("app.files.test.local", "/_jkbase/health"),
    ] {
        assert_eq!(s.get(host, path).await.0, "404", "{host}{path}");
    }
    assert_eq!(s.wakes.load(Ordering::SeqCst), 0);
    assert!(s.activity.read().await.is_empty());
    // Not its own: the name itself stays with whoever has it.
    for host in ["app.test.local", "files.test.local"] {
        assert_eq!(s.get(host, "/b/k").await.0, "503", "{host}");
    }
    assert_eq!(s.wakes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn off_these_are_names_nobody_has() {
    let s = setup(100, false, |_| {}).await;
    assert_eq!(s.get("app.files.test.local", "/b/k").await.0, "404");
    assert_eq!(s.get("files.test.local", "/b/k").await.0, "503");
    assert_eq!(s.wakes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_installer_takes_many_files_at_once() {
    let s = Arc::new(setup(1 << 20, true, |_| {}).await);
    let mut all = tokio::task::JoinSet::new();
    for _ in 0..200 {
        let s = s.clone();
        all.spawn(async move { s.get("app.files.test.local", "/b/k").await });
    }
    while let Some(got) = all.join_next().await {
        assert_eq!(got.unwrap(), ("200".into(), 1 << 20));
    }
    assert_eq!(s.files.drain_stats().served, 200);
}

/// The static edge is off here: the files address brings its own watch.
#[tokio::test]
async fn a_visitor_who_takes_nothing_is_cut_off() {
    let s = setup(32 << 20, true, |c| {
        c.limits.visitor_window = Duration::from_millis(300);
        c.limits.bodies_per_project = 1;
    })
    .await;
    let stalled = s.ask("app.files.test.local", "/b/k").await;
    timeout(Duration::from_secs(20), async {
        while s.files.drain_stats().too_slow == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // And what it held is free again.
        while s.get("app.files.test.local", "/b/k").await.0 != "200" {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("still held");
    drop(stalled);
}

/// Two visitors who take nothing hold all a project may have: the next one gets a slot at once, and
/// theirs are closed although they still have a minute to take something.
#[tokio::test]
async fn visitors_who_take_nothing_make_room_for_the_next() {
    let s = setup(32 << 20, true, |c| {
        c.limits.bodies_per_project = 2;
        c.slow = Slow {
            after: Duration::from_millis(300),
            bytes_per_sec: 1 << 20,
        };
    })
    .await;
    let host = "app.files.test.local";
    let mut stalled = [s.ask(host, "/b/k").await, s.ask(host, "/b/k").await];
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.get(host, "/b/k").await.0, "503", "too early to tell");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let next = [s.get(host, "/b/k").await, s.get(host, "/b/k").await];
    assert_eq!(next[0], ("200".into(), 32 << 20));
    // Which had a free slot, the first one's.
    assert_eq!(next[1], ("200".into(), 32 << 20));
    let st = s.files.drain_stats();
    assert_eq!((st.replaced, st.too_slow), (1, 0));
    let mut all = Vec::new();
    let mut ended = 0;
    for sock in &mut stalled {
        let read = timeout(Duration::from_millis(500), sock.read_to_end(&mut all)).await;
        ended += usize::from(matches!(read, Ok(Err(_))));
    }
    assert_eq!(ended, 1);
}

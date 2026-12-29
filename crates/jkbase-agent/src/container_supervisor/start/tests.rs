use super::*;
use crate::container_supervisor::test_support::*;
use crate::container_supervisor::{Phase, ServerStatus};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

fn status(containers: &ContainerSupervisor, name: &str) -> ServerStatus {
    let mut all = containers.status().into_iter();
    all.find(|s| s.name == name).unwrap()
}

/// As if its backoff were over.
fn due(containers: &ContainerSupervisor, name: &str) {
    let mut servers = containers.servers();
    let server = servers.iter_mut().find(|s| s.name == name).unwrap();
    server.next_restart_at = Some(Instant::now());
}

#[tokio::test]
async fn a_start_that_hangs_is_the_only_one_and_holds_up_no_other_server() {
    let containers = supervising(&[("app", free_port().await), ("other", free_port().await)]);
    let (containers, disk) = Hanging::start_of("app", containers);
    containers.end("app");
    for _ in 0..5 {
        containers.run_health_checks().await;
        due(&containers, "app");
    }
    until("the start", || disk.begun() == 1).await;
    let app = status(&containers, "app");
    assert!(!app.running && app.phase == Phase::Starting, "{app:?}");

    let old = containers.pid("other").unwrap();
    containers.end("other");
    containers.run_health_checks().await;
    until("the other one's start", || {
        containers.pid("other").is_some_and(|pid| pid != old)
    })
    .await;

    assert_eq!((disk.begun(), containers.pid("app")), (1, None));
    disk.let_one_through();
    until("its end", || containers.pid("app").is_some()).await;
    let app = status(&containers, "app");
    assert!(app.running && app.phase == Phase::Starting, "{app:?}");
    containers.run_health_checks().await;
    assert_eq!(disk.begun(), 1);
    assert_eq!(containers.servers()[0].restart_count, 1);
}

/// A start that fails, and a process that ends before anyone looks, are tried again: after the
/// backoff, which grows.
#[tokio::test]
async fn a_failed_start_is_tried_again_after_its_backoff() {
    let begun = Arc::new(AtomicUsize::new(0));
    let count = begun.clone();
    let containers = supervising(&[("app", free_port().await)]).starting_by(move |_| {
        match count.fetch_add(1, Ordering::SeqCst) {
            0 => anyhow::bail!("no"),
            1 => Ok(tokio::process::Command::new("true").spawn()?),
            _ => Ok(alive_child()),
        }
    });
    containers.end("app");
    for tries in 1..=3 {
        let before = Instant::now();
        // The second one's process may take a moment to end.
        until("a start", || {
            let now = Instant::now() + Duration::from_millis(1);
            let mut servers = containers.servers();
            containers.is_up(&mut servers[0], now);
            servers[0].restart_count == tries
        })
        .await;
        until("its end", || !containers.servers()[0].starting).await;
        let next = containers.servers()[0].next_restart_at.unwrap();
        let wait = Duration::from_secs(1 << (tries - 1));
        assert!(next >= before + wait, "after try {tries}");
        containers.run_health_checks().await;
        assert_eq!(begun.load(Ordering::SeqCst), tries as usize, "too early");
        due(&containers, "app");
    }
    assert!(status(&containers, "app").running);
}

/// Else it would count as under way for good.
#[tokio::test]
async fn a_start_that_panics_has_failed() {
    let containers = supervising(&[("app", free_port().await)]).starting_by(|_| panic!("as asked"));
    containers.end("app");
    containers.run_health_checks().await;
    until("its end", || !containers.servers()[0].starting).await;
    let failed = containers.servers()[0].start_error.take().unwrap();
    assert_eq!(failed.to_string(), "the start panicked");
    let containers = containers.starting_by(|_| Ok(alive_child()));
    due(&containers, "app");
    containers.run_health_checks().await;
    until("the next one", || containers.pid("app").is_some()).await;
}

/// With the supervisor gone nobody would ever stop it.
#[tokio::test]
async fn what_is_started_for_a_supervisor_that_is_gone_is_killed() {
    let pid = Arc::new(AtomicUsize::new(0));
    let (containers, disk) = Hanging::start_of("app", supervising(&[("app", free_port().await)]));
    let (hangs, started) = (containers.spawn.clone(), pid.clone());
    // Not `alive_child`, which ends when dropped.
    let containers = containers.starting_by(move |spec| {
        hangs(spec)?;
        let child = tokio::process::Command::new("sleep").arg("60").spawn()?;
        started.store(child.id().unwrap() as usize, Ordering::SeqCst);
        Ok(child)
    });
    containers.end("app");
    containers.run_health_checks().await;
    until("the start", || disk.begun() == 1).await;
    drop(containers);
    disk.let_one_through();
    until("it is started", || pid.load(Ordering::SeqCst) != 0).await;
    until(
        "it is killed",
        || !exists(pid.load(Ordering::SeqCst) as i32),
    )
    .await;
}

/// The mail server's runs, which aren't in the list.
#[tokio::test]
async fn what_is_started_for_a_caller_that_is_gone_is_killed() {
    let pid = Arc::new(AtomicUsize::new(0));
    let started = pid.clone();
    let (let_through, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    let containers = supervising(&[("app", free_port().await)]).starting_by(move |_| {
        wait.lock().unwrap().recv()?;
        let child = tokio::process::Command::new("sleep").arg("60").spawn()?;
        started.store(child.id().unwrap() as usize, Ordering::SeqCst);
        Ok(child)
    });
    let spec = Spec {
        name: "mail".into(),
        manifest: containers.servers()[0].manifest.clone(),
        rootfs_dir: PathBuf::new(),
        layers: None,
    };
    let given_up = tokio::time::timeout(Duration::from_millis(50), containers.spawn(spec)).await;
    assert!(given_up.is_err());
    let_through.send(()).unwrap();
    until("it is started", || pid.load(Ordering::SeqCst) != 0).await;
    until(
        "it is killed",
        || !exists(pid.load(Ordering::SeqCst) as i32),
    )
    .await;
}

/// What a probe found out about a process says nothing of the one that took its place meanwhile.
#[tokio::test]
async fn a_probe_counts_only_for_the_process_it_was_of() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let containers = supervising(&[("app", port)]);
    let pass = containers.run_health_checks();
    tokio::pin!(pass);
    // It has begun its probe, which can't end before this task lets the runtime go on.
    assert!(futures_util::poll!(&mut pass).is_pending());
    containers.servers()[0].set_process(alive_child());
    pass.await;
    assert!(!status(&containers, "app").healthy);

    // Nor of one that is to go.
    let pass = containers.run_health_checks();
    tokio::pin!(pass);
    assert!(futures_util::poll!(&mut pass).is_pending());
    containers.servers()[0].replacing = true;
    pass.await;
    assert!(!status(&containers, "app").healthy);
    containers.servers()[0].replacing = false;
    containers.run_health_checks().await;
    assert!(status(&containers, "app").healthy);
}

/// Nor of the next one while it is started, or if that fails, though no process came between.
#[tokio::test]
async fn a_late_probe_doesnt_speak_for_a_start() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (containers, disk) = Hanging::start_of("app", supervising(&[("app", port)]));
    let mut disk = Some(disk);
    for fails in [false, true] {
        let pass = containers.run_health_checks();
        tokio::pin!(pass);
        assert!(futures_util::poll!(&mut pass).is_pending());
        containers.end("app");
        {
            let mut servers = containers.servers();
            let app = &mut servers[0];
            app.process = None;
            app.restart_count = 3;
            containers.begin_start(app);
        }
        if fails {
            drop(disk.take());
            // Not `until`, which would let the probe go on.
            while containers.servers()[0].starting {
                std::thread::yield_now();
            }
        }
        pass.await;
        assert_eq!(containers.servers()[0].starting, !fails);
        let app = status(&containers, "app");
        assert!(!app.healthy && !app.running, "{app:?}");
        assert_eq!(containers.servers()[0].restart_count, 3);
        if let Some(disk) = &disk {
            disk.let_one_through();
            until("its end", || containers.pid("app").is_some()).await;
        }
    }
}

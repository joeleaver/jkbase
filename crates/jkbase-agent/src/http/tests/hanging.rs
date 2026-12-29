//! The health answer and an app's visitors while a disk hangs. The answer is asked for on a runtime
//! with one worker, as in a VM with one CPU.

use super::*;
use crate::backends::connect_to_server;
use crate::container_supervisor::RouteTarget;
use crate::container_supervisor::test_support::{Hanging, free_port, until};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

/// Asked from outside the runtime: with its one worker taken, no timeout of its own would come.
fn health(addr: SocketAddr, query: &str) -> serde_json::Value {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    let limit = Some(Duration::from_secs(10));
    stream.set_read_timeout(limit).unwrap();
    let head = format!("GET /_jkbase/health{query} HTTP/1.0\r\nhost: jkbase\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    let mut said = String::new();
    let answered = stream.read_to_string(&mut said);
    answered.expect("the health answer hangs");
    let (head, body) = said.split_once("\r\n\r\n").unwrap();
    assert!(head.contains(" 200 "), "{said}");
    serde_json::from_str(body).unwrap()
}

/// A request for the app: let through to it, or the status and `Retry-After` it is refused with.
async fn visit(app: RouteTarget) -> Result<(), (u16, bool)> {
    match connect_to_server(app.port, &app.readiness).await {
        Ok(_) => Ok(()),
        Err(no) => Err((
            no.status().as_u16(),
            no.headers().contains_key("retry-after"),
        )),
    }
}

const RETRY: Result<(), (u16, bool)> = Err((503, true));

fn app(containers: &ContainerSupervisor) -> RouteTarget {
    containers.get_server_for_route("app").unwrap()
}

/// Visitors wait for the start, whether they came before it began or since, and reach the new
/// process. The answer waits for nothing.
#[test]
fn a_server_whose_start_hangs_holds_its_visitors_but_not_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    // Dropped before the runtime, whatever fails: what hangs then ends.
    let port = runtime.block_on(free_port());
    let (containers, disk) = {
        let _inside = runtime.enter();
        Hanging::start_of("app", supervising(&[("app", port)]))
    };
    let from_before = app(&containers);
    containers.end("app");
    let state = agent_state(dir.path(), containers);
    let containers = state.containers.clone();
    let addr = runtime.block_on(serve_state(state, false));

    let supervised = containers.clone();
    runtime.spawn(async move {
        loop {
            supervised.run_health_checks().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let until = Instant::now() + Duration::from_secs(20);
    while disk.begun() == 0 {
        assert!(Instant::now() < until, "nothing is started");
        std::thread::sleep(Duration::from_millis(5));
    }
    let visitors = [from_before, app(&containers)].map(|app| runtime.spawn(visit(app)));
    std::thread::sleep(Duration::from_millis(200));
    for visitor in &visitors {
        assert!(!visitor.is_finished(), "sent away during the start");
    }
    let asked = Instant::now();
    assert!(!containers.status()[0].running);
    for query in ["", "?x=1", "?disk=7"] {
        let app = &health(addr, query)["servers"][0];
        assert_eq!(
            (&app["running"], &app["phase"]),
            (&false.into(), &"starting".into())
        );
    }
    assert!(asked.elapsed() < Duration::from_secs(5));
    assert!(visitors.iter().all(|v| !v.is_finished()));
    assert_eq!(disk.begun(), 1);
    disk.let_one_through();
    let until = Instant::now() + Duration::from_secs(20);
    while health(addr, "")["servers"][0]["running"] != true {
        assert!(Instant::now() < until, "it isn't started");
    }
    let _app = runtime.block_on(TcpListener::bind(("127.0.0.1", port)));
    for visitor in visitors {
        assert_eq!(runtime.block_on(visitor).unwrap(), Ok(()));
    }
}

#[tokio::test]
async fn a_start_that_fails_lets_its_visitors_go_at_once() {
    let port = free_port().await;
    let (containers, disk) = Hanging::start_of("app", supervising(&[("app", port)]));
    containers.end("app");
    containers.run_health_checks().await;
    until("the start", || disk.begun() == 1).await;
    let waiting = tokio::spawn(visit(app(&containers)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished());

    let failed = Instant::now();
    drop(disk);
    assert_eq!(waiting.await.unwrap(), RETRY);
    // Nor does anyone wait in the pause before the next one.
    containers.run_health_checks().await;
    assert_eq!(visit(app(&containers)).await, RETRY);
    assert!(failed.elapsed() < Duration::from_secs(5));
}

/// On a clock that jumps to whatever is waited for.
#[tokio::test(start_paused = true)]
async fn a_start_that_hangs_holds_visitors_for_one_window_in_all() {
    let port = free_port().await;
    let (containers, _disk) = Hanging::start_of("app", supervising(&[("app", port)]));
    containers.end("app");
    let begun = tokio::time::Instant::now();
    containers.run_health_checks().await;
    assert_eq!(visit(app(&containers)).await, RETRY);
    let waited = begun.elapsed().as_secs();
    assert!((29..=31).contains(&waited), "{waited} s");
    containers.run_health_checks().await;
    assert_eq!(visit(app(&containers)).await, RETRY);
    assert!(begun.elapsed().as_secs() <= waited + 1, "waited anew");
}

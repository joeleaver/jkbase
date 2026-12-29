//! The health answer while a disk hangs, on a runtime with one worker, as in a VM with one CPU.

use super::*;
use crate::container_supervisor::test_support::Hanging;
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

#[test]
fn a_server_whose_start_hangs_does_not_hold_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    // Dropped before the runtime, whatever fails: what hangs then ends.
    let (containers, disk) = {
        let _inside = runtime.enter();
        Hanging::start_of("app", supervising(&[("app", 1)]))
    };
    containers.end("app");
    let state = agent_state(dir.path(), containers);
    let containers = state.containers.clone();
    let addr = runtime.block_on(serve_state(state, false));

    runtime.spawn(async move {
        loop {
            containers.run_health_checks().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let until = Instant::now() + Duration::from_secs(20);
    while disk.begun() == 0 {
        assert!(Instant::now() < until, "nothing is started");
        std::thread::sleep(Duration::from_millis(5));
    }
    for query in ["", "?x=1", "?disk=7"] {
        let app = &health(addr, query)["servers"][0];
        assert_eq!(
            (&app["running"], &app["phase"]),
            (&false.into(), &"exited".into())
        );
    }
    assert_eq!(disk.begun(), 1);
    disk.let_one_through();
    let until = Instant::now() + Duration::from_secs(20);
    while health(addr, "")["servers"][0]["running"] != true {
        assert!(Instant::now() < until, "it isn't started");
    }
}

//! Test fixtures for code that waits on a server process's readiness.

use tokio::net::TcpListener;
use tokio::process::{Child, Command};

/// A port nothing is listening on right now (bound once to pick it, then released).
pub(crate) async fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap().port()
}

/// A live child that stands in for a server process that hasn't bound its port.
pub(crate) fn alive_child() -> Child {
    Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

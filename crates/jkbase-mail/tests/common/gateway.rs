//! SMTP submission fixtures: a client bound to a chosen loopback address plays a VM (the server
//! sees that address as its source, as it sees a source-guarded VM's), and the edge's submission
//! listener over the harness.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use base64::Engine as _;
use jkbase_control::store::*;
use jkbase_mail::api::ApiState;
use jkbase_mail::submission::{self, SubmissionOptions};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::watch;

use super::smtp::Client;
use super::*;

/// The harness project's app VM, its dedicated DB VM, an address with no allocation, and the app
/// VMs of a second project of the same tenant and of a project of another tenant.
pub const APP: &str = "127.0.0.2";
pub const DB: &str = "127.0.0.3";
pub const STRANGER: &str = "127.0.0.4";
pub const SIBLING: &str = "127.0.0.5";
pub const OTHER: &str = "127.0.0.6";

pub fn alloc(store: &Store, vm_id: &str, ip: &str) {
    store
        .save_vm_allocation(&VmAllocation {
            project_id: vm_id.into(),
            ip: ip.into(),
            tap_device: format!("tap-{vm_id}"),
            mac: "AA:FC:00:00:00:02".into(),
            host_id: String::new(),
            placement_epoch: 0,
            // Took the address a minute before any test connection (this host's clock).
            held_since: Some(jkbase_control::host_clock::HeldSince {
                mono_ms: jkbase_control::host_clock::mono_ms().saturating_sub(60_000),
                ..jkbase_control::host_clock::HeldSince::now("")
            }),
        })
        .unwrap();
}

pub struct Setup {
    pub h: Harness,
    pub edge: Edge,
    pub addr: SocketAddr,
    /// The other tenant's key (for `AUTH` from the wrong VM).
    pub other_key: String,
    pub _stop: watch::Sender<bool>,
}

/// Submission sessions at once, in all, in [`setup_opts`]'s default.
pub const MAX_CONNECTIONS: usize = 64;

/// A submission listener over a harness with the VMs above: `per_vm` and `per_tenant` sessions,
/// `max_connections` in all, `tune` applied to the API state.
pub async fn setup_opts(
    per_vm: usize,
    per_tenant: usize,
    max_connections: usize,
    tune: impl FnOnce(&mut ApiState),
) -> Setup {
    let mut h = Harness::new().await;
    let _ = sender(&h.store, "p2", TENANT, "sibling.example", true);
    let other_key = sender(&h.store, "p3", "t2", "other.example", true);
    alloc(&h.store, PROJECT, APP);
    alloc(&h.store, &format!("{PROJECT}.db"), DB);
    alloc(&h.store, "p2", SIBLING);
    alloc(&h.store, "p3", OTHER);
    let edge = h.edge_tuned(h.policy.clone(), None, tune).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    h.serve_attest(addr);
    let (stop, rx) = watch::channel(false);
    let opts = SubmissionOptions {
        hostname: "mail.jkbase.test".into(),
        max_connections,
        per_vm,
        per_tenant,
        drain_grace: Duration::from_secs(1),
    };
    tokio::spawn(submission::run(listener, opts, edge.state.clone(), rx));
    Setup {
        h,
        edge,
        addr,
        other_key,
        _stop: stop,
    }
}

pub async fn setup_with(per_vm: usize, tune: impl FnOnce(&mut ApiState)) -> Setup {
    setup_opts(per_vm, 32, MAX_CONNECTIONS, tune).await
}

pub async fn setup() -> Setup {
    setup_with(8, |_| {}).await
}

/// A connection from `from`, as a VM at that address would make it.
pub async fn from(src: &str, to: SocketAddr) -> Client<TcpStream> {
    let s = TcpSocket::new_v4().unwrap();
    s.bind(SocketAddr::new(src.parse::<IpAddr>().unwrap(), 0))
        .unwrap();
    Client::new(s.connect(to).await.unwrap())
}

pub fn plain(user: &str, pass: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("\0{user}\0{pass}"))
}

/// MAIL, RCPT, DATA and the message: the final reply.
pub async fn send(c: &mut Client<TcpStream>, message: &str) -> (u16, String) {
    assert_eq!(c.cmd("MAIL FROM:<app@acme.example>").await, 250);
    assert_eq!(c.cmd("RCPT TO:<bob@example.org>").await, 250);
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(format!("{message}.\r\n").as_bytes()).await;
    c.reply().await.expect("closed")
}

pub fn message(from: &str, extra: &str) -> String {
    format!(
        "From: Acme <{from}>\r\nTo: bob@example.org\r\nSubject: Your receipt\r\n{extra}\r\n\
         Thanks for your order.\r\n"
    )
}

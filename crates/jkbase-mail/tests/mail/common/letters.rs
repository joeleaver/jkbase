//! A project's mail VM and another tenant's, that submit letters over real sockets.

use jkbase_control::store::*;
use jkbase_mail::api::ApiState;
use tokio::net::TcpStream;

use super::gateway::*;
use super::smtp::Client;
use super::*;

/// The mail VMs of the harness project and of another tenant's.
pub const MAIL: &str = "127.0.0.8";
pub const OTHER_MAIL: &str = "127.0.0.9";
pub const JO: &str = "jo@acme.example";
pub const EVE: &str = "eve@other.example";

pub async fn mailboxes() -> Setup {
    mailboxes_with(|_| {}).await
}

pub async fn mailboxes_with(tune: impl FnOnce(&mut ApiState)) -> Setup {
    let s = setup_with(8, tune).await;
    test_support::mailbox(&s.h.store, PROJECT, TENANT, JO, now());
    test_support::mailbox(&s.h.store, "p3", "t2", EVE, now());
    alloc(&s.h.store, &format!("{PROJECT}.mail"), MAIL);
    alloc(&s.h.store, "p3.mail", OTHER_MAIL);
    s
}

pub async fn connect(s: &Setup, ip: &str) -> Client<TcpStream> {
    let mut c = from(ip, s.addr).await;
    c.hello().await;
    c
}

/// One transaction; the final reply.
pub async fn write(c: &mut Client<TcpStream>, from: &str, to: &[&str], msg: &str) -> (u16, String) {
    assert_eq!(c.cmd(&format!("MAIL FROM:<{from}>")).await, 250);
    for t in to {
        assert_eq!(c.cmd(&format!("RCPT TO:<{t}>")).await, 250);
    }
    assert_eq!(c.cmd("DATA").await, 354);
    c.send(format!("{msg}.\r\n").as_bytes()).await;
    c.reply().await.expect("closed")
}

pub fn queued((code, text): (u16, String)) -> String {
    assert_eq!(code, 250, "{text}");
    let id = text.strip_prefix("2.0.0 queued as ").unwrap();
    id.split_whitespace().next().unwrap().to_string()
}

/// A letter from jo to `to`, queued.
pub async fn letter(s: &Setup, to: &[&str]) -> String {
    let mut c = connect(s, MAIL).await;
    queued(write(&mut c, JO, to, &message(JO, "")).await)
}

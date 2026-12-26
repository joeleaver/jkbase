//! What the program says of wrong passwords, as the agent reads it for the host's count (§4.3).

use super::harness::*;
use crate::container_supervisor::log_pipe::drain_lines;
use crate::container_supervisor::mail::MAIL_SERVER_NAME as MAIL;
use crate::log_sink::LogSink;
use base64::Engine;
use hyper::StatusCode;
use jkbase_common::mailbox::{IMAP_PORT, SUBMISSION_PORT};
use std::sync::Arc;
use std::time::Duration;

const STREAMS: [&str; 2] = ["stdout", "stderr"];

/// Every attempt is one, whichever way the program says it, and nothing else is.
pub async fn wrong_passwords_are_counted_exactly(mail: &Mail, user: &Mailbox) {
    let before = STREAMS.map(|s| mail.printed(s).len());

    // IMAP until the program ends the session, by other words the last time.
    const TRIES: &str = "198.51.100.21";
    let mut c = Line::open(TRIES, IMAP_PORT).await;
    c.line().await;
    let mut imap = 0;
    loop {
        let said = c.imap(&format!("LOGIN {} wrong", user.address)).await;
        // An empty line is the end of it: that one wasn't heard.
        if !said.contains("a1 ") && !said.contains("BYE") {
            break;
        }
        imap += 1;
        if said.contains("BYE") {
            break;
        }
        assert!(imap < 20, "no end: {said}");
    }
    assert!(imap > 1, "{imap}");

    // Submission, the same.
    const SENDS: &str = "2001:db8:5::21";
    let mut c = Line::open(SENDS, SUBMISSION_PORT).await;
    c.smtp_answer().await;
    c.smtp("EHLO laptop").await;
    let wrong = format!("\0{}\0wrong", user.address);
    let wrong = base64::engine::general_purpose::STANDARD.encode(wrong);
    let mut smtp = 0;
    loop {
        let said = c.smtp(&format!("AUTH PLAIN {wrong}")).await;
        if !said.starts_with("535") && !said.starts_with("421") {
            break;
        }
        smtp += 1;
        if said.starts_with("421") {
            break;
        }
        assert!(smtp < 20, "no end: {said}");
    }
    assert!(smtp > 1, "{smtp}");

    // Signing out in a session makes the program count its tries anew: the host has to end it.
    const RETURNS: &str = "198.51.100.24";
    let (name, password) = user.login();
    let mut c = Line::open(RETURNS, IMAP_PORT).await;
    c.line().await;
    for _ in 0..3 {
        for _ in 0..3 {
            let said = c.imap(&format!("LOGIN {} wrong", user.address)).await;
            assert!(said.contains("a1 NO"), "{said}");
        }
        let said = c.imap(&format!("LOGIN {name} {password}")).await;
        assert!(said.contains("a1 OK"), "{said}");
        let said = c.imap("UNAUTHENTICATE").await;
        assert!(said.contains("a1 OK"), "{said}");
    }

    // A name made up to read like the event's own values.
    const FORGES: &str = "198.51.100.22";
    let mut c = Line::open(FORGES, IMAP_PORT).await;
    c.line().await;
    let forged = r#"x\", remoteIp = 203.0.113.9, listenerId = \"http\", y = \"\\"#;
    let said = c.imap(&format!(r#"LOGIN "{forged}" wrong"#)).await;
    assert!(said.contains("a1 NO"), "{said}");

    // None: the right password, and calendars, where the host sees the answer.
    drop(Line::imap_as(user).await);
    drop(Line::submission_as(user).await);
    let login = Some((user.address.as_str(), "wrong"));
    let dav = http("198.51.100.23", login, "PROPFIND", "/dav/cal/", &[], "").await;
    assert_eq!(dav.status, StatusCode::UNAUTHORIZED);

    let want = [(TRIES, imap), (SENDS, smtp), (RETURNS, 9), (FORGES, 1)];
    let mut want: Vec<_> = want
        .iter()
        .flat_map(|(a, n)| vec![a.to_string(); *n])
        .collect();
    want.sort();
    // The program writes its log a little later than it answers; the calendar's is the last.
    let start = std::time::Instant::now();
    loop {
        let (from, log) = heard(mail, &before).await;
        if log.contains("198.51.100.23") && from.len() >= want.len() {
            assert_eq!(from, want, "{log}");
            return;
        }
        assert!(start.elapsed() < WAIT, "{from:?}\n{log}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whom the agent counts in what the program has printed since `before`, each stream read as the
/// supervisor reads it, and that text.
async fn heard(mail: &Mail, before: &[usize; 2]) -> (Vec<String>, String) {
    let (sink, mut text) = (Arc::new(LogSink::new()), String::new());
    for (stream, before) in STREAMS.into_iter().zip(before) {
        let printed = mail.printed(stream).split_off(*before);
        drain_lines(printed.as_bytes(), sink.clone(), MAIL.into(), stream).await;
        text += &printed;
    }
    let rows = sink.wrong_passwords.since(0, "").rows;
    let mut from: Vec<_> = rows.iter().map(|r| r.client.ip().to_string()).collect();
    from.sort();
    assert!(
        rows.iter().all(|r| r.client.port() == 50000),
        "the header's"
    );
    (from, text)
}

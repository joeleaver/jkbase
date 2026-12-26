//! What the program says of wrong passwords, as the agent reads it for the host's count (§4.3).

use super::harness::*;
use crate::mailbox::wrong_passwords::Reader;
use base64::Engine;
use hyper::StatusCode;
use jkbase_common::mailbox::{IMAP_PORT, SUBMISSION_PORT};
use std::time::Duration;

/// Every attempt is one, whichever way the program says it, and nothing else is.
pub async fn wrong_passwords_are_counted_exactly(mail: &Mail, user: &Mailbox) {
    let before = mail.log().len();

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

    let want = [(TRIES, imap), (SENDS, smtp), (FORGES, 1)];
    let mut want: Vec<_> = want
        .iter()
        .flat_map(|(a, n)| vec![a.to_string(); *n])
        .collect();
    want.sort();
    let read = || {
        let (mut from, log) = (Vec::new(), mail.log());
        Reader::default().read(&log.as_bytes()[before..], |a| from.push(a.to_string()));
        from.sort();
        from
    };
    // The program writes its log a little later than it answers; the calendar's is the last.
    let written = async {
        while !mail.log()[before..].contains("198.51.100.23") || read().len() < want.len() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let written = tokio::time::timeout(Duration::from_secs(20), written).await;
    assert!(written.is_ok(), "{:?}\n{}", read(), &mail.log()[before..]);
    assert_eq!(read(), want, "{}", &mail.log()[before..]);
}

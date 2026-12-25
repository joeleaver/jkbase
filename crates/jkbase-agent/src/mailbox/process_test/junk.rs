//! Which folder a letter goes to (design §5.3): the edge's word decides on a `fail`, the filter on
//! the rest, and neither loses one.

use super::delivery::send;
use super::harness::*;
use jkbase_mail_admin::Delivery;
use std::time::Duration;

/// At a name that could exist: `.example` alone costs a sender points.
const SENDER: &str = "someone@example.com";
/// The subject every spam filter takes for the worst there is: 1000 points here.
const GTUBE: &str = "XJS*C4JDBQADN1.NSBN3*2IDNEN*GTUBE-STANDARD-ANTI-UBE-TEST-EMAIL*C.34X";

/// A letter that has nothing against it, with the edge's `Received`; `name` is
/// what to find it by.
fn letter(name: &str, subject: &str, headers: &str) -> String {
    format!(
        "Received: from mx.example.com ([192.0.2.7])\r\n\tby mx.example.test with ESMTPS id 1;\r\n\t\
         Fri, 25 Dec 2026 10:00:01 +0000\r\n{headers}From: Someone <{SENDER}>\r\nTo: alice@customer.example\r\n\
         Date: Fri, 25 Dec 2026 10:00:00 +0000\r\nSubject: {subject}\r\nX-Name: {name}\r\n\r\nGood morning.\r\n"
    )
}

/// The folder the letter of this name came to, and the letter.
async fn arrives(user: &Mailbox, name: &str) -> (&'static str, String) {
    let line = format!("X-Name: {name}\r\n");
    for _ in 0..120 {
        for folder in [INBOX, JUNK] {
            let all = letters_in(user, folder).await;
            if let Some(letter) = all.into_iter().find(|l| l.contains(&line)) {
                return (folder, letter);
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("{name:?} never came");
}

async fn deliver(
    user: &Mailbox,
    name: &str,
    subject: &str,
    headers: &str,
) -> (&'static str, String) {
    let said = send(SENDER, &user.address, &letter(name, subject, headers)).await;
    assert_eq!(said, Delivery::Stored, "{name}");
    arrives(user, name).await
}

pub async fn only_a_fail_goes_to_junk(user: &Mailbox) {
    for (name, header, folder) in [
        ("word fail", "X-Jkbase-Auth: fail\r\n", JUNK),
        ("word pass", "X-Jkbase-Auth: pass\r\n", INBOX),
        ("word none", "X-Jkbase-Auth: none\r\n", INBOX),
        ("no word", "", INBOX),
        // Not the edge's header.
        ("other header", "X-Other-Auth: fail\r\n", INBOX),
    ] {
        let id = name.replace(' ', "-");
        let headers = format!("{header}Message-ID: <{id}@example.com>\r\n");
        let (is, letter) = deliver(user, name, "Lunch", &headers).await;
        assert_eq!(is, folder, "{name}: {letter}");
        // Only of a failed one are the headers changed.
        assert_eq!(letter.contains(&headers), folder == INBOX, "{letter}");
    }
}

pub async fn no_score_loses_a_letter(user: &Mailbox) {
    for (name, header) in [
        ("worst pass", "X-Jkbase-Auth: pass\r\n"),
        ("worst fail", "X-Jkbase-Auth: fail\r\n"),
    ] {
        let (is, letter) = deliver(user, name, GTUBE, header).await;
        assert_eq!(is, JUNK, "{letter}");
        assert!(letter.contains("GTUBE_TEST"), "it was scored: {letter}");
    }
}

/// The program trusts an answer to a letter in Sent whatever its score, and drops a letter whose
/// id it has already.
pub async fn a_failed_letter_joins_no_conversation(user: &Mailbox) {
    let sent = format!(
        "From: {}\r\nTo: {SENDER}\r\nMessage-ID: <asked@customer.example>\r\n\
         Subject: {GTUBE}\r\n\r\nWell?\r\n",
        user.address
    );
    let mut c = Line::imap_as(user).await;
    let append = format!("APPEND \"Sent Items\" {{{}+}}\r\n{sent}", sent.len());
    let said = c.imap(&append).await;
    assert!(said.contains("a1 OK"), "{said}");

    let answer = "In-Reply-To: <asked@customer.example>\r\n\
                  References: <asked@customer.example>\r\nMessage-ID: <answer@example.com>\r\n";
    let fail = format!("X-Jkbase-Auth: fail\r\n{answer}");
    let (is, letter) = deliver(user, "forged answer", GTUBE, &fail).await;
    assert_eq!(is, JUNK, "{letter}");
    // The real one, with the same id: it comes, and is trusted, or the above shows nothing.
    let pass = format!("X-Jkbase-Auth: pass\r\n{answer}");
    let (is, letter) = deliver(user, "real answer", GTUBE, &pass).await;
    assert_eq!(is, INBOX, "{letter}");
}

/// Submission isn't the edge: the header stays as its sender wrote it, and means nothing.
pub async fn a_colleagues_forged_word_loses_nothing(user: &Mailbox, other: &Mailbox) {
    let mut c = Line::submission_as(user).await;
    for command in [
        format!("MAIL FROM:<{}>", user.address),
        format!("RCPT TO:<{}>", other.address),
    ] {
        let said = c.smtp(&command).await;
        assert!(said.starts_with("250"), "{said}");
    }
    assert!(c.smtp("DATA").await.starts_with("354"));
    let from = format!("From: {}\r\n", user.address);
    let said = c
        .smtp(&format!(
            "{from}X-Jkbase-Auth: fail\r\nSubject: x\r\nX-Name: forged\r\n\r\nx\r\n."
        ))
        .await;
    assert!(said.starts_with("250"), "{said}");
    let (is, letter) = arrives(other, "forged").await;
    assert_eq!(is, INBOX, "{letter}");
}

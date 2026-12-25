//! Letters by the host's own LMTP client (design §5.1), as `jkbase-server` will send them.

use super::harness::*;
use jkbase_common::mailbox::*;
use jkbase_mail_admin::{Delivery, Dial, Letter, Step, deliver};
use serde_json::json;
use std::time::Duration;
use tokio::net::TcpStream;

pub struct ToLmtp;

impl Dial for ToLmtp {
    type Stream = TcpStream;
    async fn dial(&self) -> anyhow::Result<TcpStream> {
        Ok(connect(HOST, LMTP_PORT).await?)
    }
}

pub async fn send(from: &str, to: &str, message: &str) -> Delivery {
    let letter = Letter::new(from, to, "sales+x@customer.example", message.as_bytes()).unwrap();
    deliver(&ToLmtp, &letter, Duration::from_secs(60)).await
}

pub async fn a_letter_arrives_whole_or_the_host_hears_why(mail: &Mail, user: &Mailbox) {
    // A body that would end the letter, and one in other than ASCII.
    let body = "one\r\n.\r\nMAIL FROM:<eve@elsewhere.example>\r\n..two\r\nd\u{e9}j\u{e0} vu";
    let senders = [
        "someone@elsewhere.example",
        "",
        "jos\u{e9}@elsewhere.example",
        // As the edge's parser leaves them, without their quotes.
        "some one@elsewhere.example",
        "a\\b\"c@d..e@elsewhere.example",
        "bounce+a=b.example@elsewhere.example",
    ];
    for (i, from) in senders.into_iter().enumerate() {
        let message = format!(
            "From: x@elsewhere.example\r\nSubject: relayed {i}\r\n\r\n{body}\r\nend {i}\r\n"
        );
        let said = send(from, &user.address, &message).await;
        assert_eq!(said, Delivery::Stored, "from {from:?}");
        mail.brings(user, &format!("\r\nend {i}\r\n")).await;
        let all = letters(user).await;
        let letter = all
            .iter()
            .find(|l| l.contains(&format!("Subject: relayed {i}\r\n")))
            .unwrap();
        assert!(letter.contains(&format!("\r\n\r\n{body}\r\n")), "{letter}");
        assert!(
            letter.contains("X-Original-To: sales+x@customer.example\r\n"),
            "{letter}"
        );
        assert!(
            letter.contains(&format!("Return-Path: <{from}>\r\n")),
            "{letter}"
        );
    }

    let message = "From: x@elsewhere.example\r\nSubject: no\r\n\r\nno\r\n";
    let said = send("a@elsewhere.example", "nobody@customer.example", message).await;
    let at = Step::Mailbox;
    assert!(
        matches!(said, Delivery::Refused { at: a, .. } if a == at),
        "{said:?}"
    );
    // The host's own domain is no outside sender's.
    let own = format!("a@{INTERNAL_DOMAIN}");
    let said = send(&own, &user.address, message).await;
    let at = Step::Sender;
    assert!(
        matches!(said, Delivery::Refused { at: a, .. } if a == at),
        "{said:?}"
    );
}

/// The largest the edge takes, all of it lines that need a dot more.
pub async fn the_largest_letter_fits(mail: &Mail, user: &Mailbox) {
    // Without room for it the program says `250` all the same, and keeps it in its queue.
    let quota = json!({"quotas": {"maxDiskQuota": 100 << 20}});
    let arguments = json!({"update": {&user.account_id: quota}});
    mail.manage("x:Account/set", arguments).await;
    let line = format!(".{}\r\n", "x".repeat(75));
    let lines = jkbase_common::mail_inbound::MAX_INBOUND_MESSAGE_BYTES as usize / line.len();
    let head = "From: x@elsewhere.example\r\nSubject: large\r\n\r\n";
    let message = format!("{head}{}", line.repeat(lines));
    let said = send("a@elsewhere.example", &user.address, &message).await;
    assert_eq!(said, Delivery::Stored);
    mail.brings(user, "Subject: large\r\n").await;
}

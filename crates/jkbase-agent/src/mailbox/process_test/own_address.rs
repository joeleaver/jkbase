//! The script `own-address` of the settings: nobody writes as somebody else in the header either,
//! which between two mailboxes of one project no other check would see (design §6.1).

use super::harness::*;
use serde_json::{Value, json};

const ALICE: &str = "alice@customer.example";
const BOB: &str = "bob@customer.example";
/// Alice's too.
const ALIAS: &str = "al@customer.example";
const FRIEND: &str = "friend@elsewhere.example";

/// The two ways a message is handed over: `BDAT` takes the bytes as they are.
#[derive(Debug, Clone, Copy, PartialEq)]
enum By {
    Data,
    Bdat,
}

/// What the server says to a message of `user`'s with these headers.
async fn submit(user: &Mailbox, by: By, from: &str, to: &str, headers: &str) -> String {
    let mut c = Line::submission_as(user).await;
    for command in [format!("MAIL FROM:<{from}>"), format!("RCPT TO:<{to}>")] {
        let said = c.smtp(&command).await;
        assert!(said.starts_with("250"), "{command}: {said}");
    }
    let message = format!("{headers}\r\n\r\nHello\r\n");
    if by == By::Data {
        assert!(c.smtp("DATA").await.starts_with("354"));
        return c.smtp(&format!("{message}.")).await;
    }
    c.send(&format!("BDAT {} LAST", message.len())).await;
    c.send_bytes(message.as_bytes()).await;
    c.smtp_answer().await
}

pub async fn the_header_from_is_the_senders_own(mail: &Mail, user: &Mailbox) {
    assert_eq!(user.address, ALICE);
    let accounts = mail.manage("x:Account/get", json!({"ids": [user.account_id]}));
    let domain = accounts.await["list"][0]["domainId"].clone();
    let alias = json!({"0": {"name": "al", "domainId": domain, "enable": true}});
    let change = json!({"update": {&user.account_id: {"aliases": alias}}});
    mail.manage("x:Account/set", change).await;

    let many = "X-A: b\r\n".repeat(900);
    let wide = format!("X-A: {}\r\n", "b ".repeat(400)).repeat(60);
    let good = [
        (ALICE, format!("From: {ALICE}")),
        (ALICE, format!("From: Alice <{ALICE}>")),
        (ALICE, format!("From:\r\n Alice\r\n <{ALICE}>")),
        (ALICE, "FROM: ALICE@Customer.Example".into()),
        (ALICE, format!("From: {ALICE}\r\nSender: {ALICE}")),
        (ALICE, format!("From: {ALICE}\r\nReply-To: {BOB}")),
        (ALIAS, format!("From: {ALIAS}")),
        // Large ones.
        (ALICE, format!("From: {ALICE}\r\n{many}X: y")),
        (ALICE, format!("From: {ALICE}\r\n{wide}X: y")),
        (
            ALICE,
            format!("From: {ALICE}\r\nTo: {}", vec![BOB; 2000].join(",\r\n ")),
        ),
    ];
    let bad = [
        (ALICE, format!("From: {BOB}")),
        (ALICE, format!("From: {ALICE} <{BOB}>")),
        // Its own, but not the one it gave as the sender.
        (ALICE, format!("From: {ALIAS}")),
        (ALIAS, format!("From: {ALICE}")),
        // Two of them, however the second is written.
        (ALICE, format!("From: {ALICE}\r\nFrom: {BOB}")),
        (ALICE, format!("From: {BOB}\r\nFrom: {ALICE}")),
        (ALICE, format!("From: {ALICE}\r\nfrom : {BOB}")),
        (ALICE, format!("From: {ALICE}\r\nFrom\t: {BOB}")),
        (ALICE, format!("From: {ALICE}\r\nX: y\nFrom: {BOB}")),
        (ALICE, format!("From: {ALICE}\r\nno header\r\nFrom: {BOB}")),
        (ALICE, format!("From: {ALICE}\r\n \r\nFrom: {BOB}")),
        (ALICE, format!("From: {ALICE}\r\n\0From: {BOB}")),
        (ALICE, format!("From: {ALICE}\r\nFrom\0: {BOB}")),
        (ALICE, format!("From: {ALICE}\r\nFrom\r: {BOB}")),
        (ALICE, format!("From\r: {BOB}\r\nFrom: {ALICE}")),
        (ALICE, format!("From: {ALICE}\r\n{many}\0From: {BOB}")),
        (ALICE, format!("From: {ALICE}\r\n{many}From: {BOB}")),
        (ALICE, format!("{wide}From: {BOB}")),
        // Two addresses in one.
        (ALICE, format!("From: {ALICE}, {BOB}")),
        (ALICE, format!("From: <{BOB}> <{ALICE}>")),
        (ALICE, format!("From: x <{ALICE}> {BOB}")),
        (ALICE, format!("From: {BOB};{ALICE}")),
        (ALICE, format!("From: <{BOB}:{ALICE}>")),
        (ALICE, format!("From: Team: {ALICE}, {BOB};")),
        // None.
        (ALICE, "Subject: none".into()),
        (ALICE, "From:".into()),
        (ALICE, "From: Alice".into()),
        (ALICE, "From: Team: ;".into()),
        // Somebody else wrote it, it says.
        (ALICE, format!("From: {ALICE}\r\nSender: {BOB}")),
        (
            ALICE,
            format!("From: {ALICE}\r\nSender: {ALICE}\r\nSender: {BOB}"),
        ),
        (ALICE, format!("From: {ALICE}\r\nSender:")),
        // More than the server reads.
        (
            ALICE,
            format!("From: {ALICE}\r\n{}From: {BOB}", many.repeat(111)),
        ),
    ];
    for by in [By::Data, By::Bdat] {
        for (from, headers) in &good {
            let said = submit(user, by, from, FRIEND, headers).await;
            let start: String = headers.chars().take(200).collect();
            assert!(said.starts_with("250"), "{by:?} {start:?}: {said}");
        }
        for (from, headers) in &bad {
            let said = submit(user, by, from, FRIEND, headers).await;
            let start: String = headers.chars().take(200).collect();
            assert!(said.starts_with("55"), "{by:?} {start:?}: {said}");
        }
    }
}

/// **A script that ends in an error lets the message through** as if it had said nothing, so this
/// one refuses first. Here it runs out of its allowance, wherever that is.
pub async fn a_check_that_breaks_off_refuses() {
    let mut broke_off = 0;
    for allowance in [2, 6, 10, 1000] {
        let mut mail = Mail::new();
        let path = mail.paths.layer_seen.join("settings.json");
        let settings = std::fs::read_to_string(&path).unwrap();
        let mut settings: Value = serde_json::from_str(&settings).unwrap();
        let step = json!({"why": "a test", "set": "x:SieveSystemInterpreter",
            "value": {"maxCpuCycles": allowance}});
        settings["steps"].as_array_mut().unwrap().push(step);
        std::fs::write(&path, settings.to_string()).unwrap();
        mail.prepare().await.unwrap();
        mail.serve().await;
        let user = mail.make_mailbox("alice", "customer.example").await;
        let said = submit(&user, By::Data, ALICE, FRIEND, &format!("From: {BOB}")).await;
        assert!(["451", "550"].contains(&&said[..3]), "{allowance}: {said}");
        broke_off += usize::from(said.starts_with("451"));
        mail.stop().await;
    }
    assert!((1..4).contains(&broke_off), "{broke_off} of 4 broke off");
}

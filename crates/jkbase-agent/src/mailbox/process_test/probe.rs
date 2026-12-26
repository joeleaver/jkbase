//! The probe's mailbox by the host's own two calls (design §5.4).

use super::delivery::{ToLmtp, send};
use super::harness::*;
use super::management::Way;
use jkbase_common::mailbox::*;
use jkbase_mail_admin::{
    Delivery, Letter, Step, clear_probe, deliver, holds as asked, probe_arrived, remake_probe,
};
use serde_json::{Value, json};
use std::time::Duration;

/// A probe as the server sends it: no sender, and an id of its own.
async fn probe(n: usize) -> Delivery {
    let message = format!(
        "From: {PROBE_ADDRESS}\r\nMessage-ID: <{n}@{INTERNAL_DOMAIN}>\r\nSubject: probe\r\n\r\n{n}\r\n"
    );
    let letter = Letter::new("", PROBE_ADDRESS, PROBE_ADDRESS, message.as_bytes()).unwrap();
    deliver(&ToLmtp, &letter, Duration::from_secs(60)).await
}

async fn account(mail: &Mail) -> Option<Value> {
    let all = mail.manage("x:Account/get", json!({"ids": null})).await;
    let domain = json!({"filter": {"name": INTERNAL_DOMAIN}});
    let domain = mail.manage("x:Domain/query", domain).await["ids"][0].clone();
    let mut all = all["list"].as_array().unwrap().iter();
    let ours = |a: &&Value| a["name"] == PROBE_ACCOUNT && a["domainId"] == domain;
    all.find(ours).cloned()
}

async fn letters_held(mail: &Mail) -> usize {
    let id = account(mail).await.expect("the probe's account")["id"].clone();
    let held = mail.manage("Email/query", json!({"accountId": id})).await;
    held["ids"].as_array().unwrap().len()
}

/// A `250` means queued: the letters are in the mailbox a moment later.
async fn holds(mail: &Mail, letters: usize) {
    for _ in 0..120 {
        if letters_held(mail).await == letters {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("not {letters} but {}", letters_held(mail).await);
}

async fn clear(mail: &Mail) {
    let way = Way::whole();
    clear_probe(&way.client(mail)).await.unwrap();
    assert_eq!(letters_held(mail).await, 0);
}

async fn remake(mail: &Mail) {
    let way = Way::whole();
    remake_probe(&way.client(mail)).await.unwrap();
}

pub async fn emptied_and_nobody_elses_is(mail: &Mail, user: &Mailbox) {
    let theirs = "From: x@elsewhere.example\r\nSubject: theirs\r\n\r\nkept\r\n";
    let said = send("x@elsewhere.example", &user.address, theirs).await;
    assert_eq!(said, Delivery::Stored);
    mail.brings(user, "Subject: theirs\r\n").await;
    clear(mail).await;
    for n in 0..3 {
        assert_eq!(probe(n).await, Delivery::Stored);
    }
    holds(mail, 3).await;
    clear(mail).await;
    assert_eq!(letters(user).await.len(), 1);
}

/// What an upgrade asks of a server (design §3.6): that a letter can be read back, and what it holds,
/// which is the same after a restart.
pub async fn read_back_and_all_is_there(mail: &mut Mail, user: &Mailbox) {
    let way = Way::whole();
    let arrived = async |mail: &Mail, n: usize| {
        let name = format!("{n}@{INTERNAL_DOMAIN}");
        probe_arrived(&way.client(mail), &name).await.unwrap()
    };
    clear(mail).await;
    assert!(!arrived(mail, 30).await, "of an empty mailbox");
    for n in [30, 31] {
        assert_eq!(probe(n).await, Delivery::Stored);
    }
    holds(mail, 2).await;
    assert!(arrived(mail, 30).await && arrived(mail, 31).await);
    assert!(!arrived(mail, 3).await && !arrived(mail, 32).await);

    let before = asked(&way.client(mail)).await.unwrap();
    mail.stop().await;
    mail.serve().await;
    let after = asked(&way.client(mail)).await.unwrap();
    assert_eq!(before.differs(&after), None, "{before:?}, {after:?}");
    assert!(arrived(mail, 30).await);
    clear(mail).await;
    assert!(!arrived(mail, 30).await);
    let after = asked(&way.client(mail)).await.unwrap();
    assert_eq!(before.differs(&after), None, "the probe's own don't count");

    // One letter more may have been on its way; one that is gone was lost.
    let letter = "From: x@elsewhere.example\r\nSubject: another\r\n\r\nmore\r\n";
    let said = send("x@elsewhere.example", &user.address, letter).await;
    assert_eq!(said, Delivery::Stored);
    mail.brings(user, "Subject: another\r\n").await;
    let more = asked(&way.client(mail)).await.unwrap();
    assert_eq!(before.differs(&more), None);
    let lost = more.differs(&before).expect("a letter is missing");
    assert!(lost.contains("bytes"), "{lost}");
}

pub async fn made_anew_it_takes_letters_again(mail: &mut Mail, user: &Mailbox) {
    let first = account(mail).await.unwrap();
    // One that is as it should be, one that may not receive, and none.
    remake(mail).await;
    let second = account(mail).await.unwrap();
    assert_ne!(first["id"], second["id"]);
    for same in ["@type", "quotas", "aliases", "memberGroupIds"] {
        assert_eq!(first[same], second[same], "{same}");
    }
    assert_eq!(probe(10).await, Delivery::Stored);
    holds(mail, 1).await;

    let none = json!({"@type": "Merge", "enabledPermissions": {},
        "disabledPermissions": {"emailReceive": true}});
    let change = json!({"update": {second["id"].as_str().unwrap(): {"permissions": none}}});
    mail.manage("x:Account/set", change).await;
    // LMTP takes it all the same, and it never gets there.
    assert_eq!(probe(20).await, Delivery::Stored);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(letters_held(mail).await, 1);
    remake(mail).await;
    assert_eq!(probe(11).await, Delivery::Stored);
    holds(mail, 1).await;

    let id = account(mail).await.unwrap()["id"].clone();
    mail.manage("x:Account/set", json!({"destroy": [id]})).await;
    assert!(account(mail).await.is_none());
    let said = probe(12).await;
    let refused = matches!(
        said,
        Delivery::Refused {
            at: Step::Mailbox,
            ..
        }
    );
    assert!(refused, "{said:?}");
    let way = Way::whole();
    assert!(clear_probe(&way.client(mail)).await.is_err());
    remake(mail).await;
    assert_eq!(probe(13).await, Delivery::Stored);
    holds(mail, 1).await;
    clear(mail).await;

    // The next boot, with a new secret, takes it for its own.
    mail.stop().await;
    mail.facts.admin_secret = "second-secret-of-the-host-9876543210".into();
    mail.prepare().await.unwrap();
    mail.serve().await;
    assert_eq!(probe(14).await, Delivery::Stored);
    holds(mail, 1).await;
    clear(mail).await;
    assert_eq!(letters(user).await.len(), 1);
}

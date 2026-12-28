//! All that mailboxes can do against the server's memory, at the same time, over about as many
//! connections as the host lets through (docs/mail-vm.md).

use super::downloads::{Bait, FULL, bob, others_go_on};
use super::harness::*;
use super::memory::{Load, Text, Watch, keeps_to_it, letter};
use super::passing::{MOST, XML, begun, dav, mailboxes, own_letter, put};
use super::uploads::these_wait;
use jkbase_common::mailbox::HTTP_PORT;
use std::time::Duration;
use tokio::task::JoinSet;

/// Meanwhile somebody else gets letters, large ones are stored, and mail comes in from outside. All
/// of it arrives.
pub async fn everything_at_once_keeps_to_the_memory(mail: &mut Mail) {
    const EVENTS: usize = 40;
    let bait = Bait::new(mail).await;
    let bob = bob(mail).await;
    let users = mailboxes(mail, "all", 32).await;
    for user in &users[..4] {
        put(user, EVENTS, 430_000).await;
    }
    mail.stop().await;
    mail.serve().await;
    let watch = Watch::new(mail);

    // Answers that nobody reads.
    let lists = "a ENABLE QRESYNC\r\na SELECT many (QRESYNC ({V} 1))";
    let (_letters, _lists) = tokio::join!(
        bait.taken(16, "large", FULL, true),
        bait.taken(8, "many", lists, false)
    );
    keeps_to_it(&watch, "unread answers");
    let mut dav_open = Vec::new();
    let hrefs: String = (0..EVENTS)
        .map(|n| format!("<D:href>{{}}/{n}.ics</D:href>"))
        .collect();
    for user in users[..4].iter().cycle().take(8) {
        let body = format!(
            "<C:calendar-multiget xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
             <D:prop><C:calendar-data/></D:prop>{}</C:calendar-multiget>",
            hrefs.replace("{}", &super::passing::home(user))
        );
        let mut c = Line::open(CLIENT, HTTP_PORT).await;
        c.send_bytes(dav(user, "REPORT", "", XML, &body).as_bytes())
            .await;
        dav_open.push(c);
    }
    // Requests, letters to be sent and letters to be stored that don't end.
    let body = "x".repeat(MOST);
    for user in users[4..].iter().cycle().take(100) {
        let request = dav(user, "PROPFIND", "", XML, &body);
        let mut c = Line::open(CLIENT, HTTP_PORT).await;
        c.send_bytes(&request.as_bytes()[..request.len() - 1]).await;
        dav_open.push(c);
    }
    let mut never_end = JoinSet::new();
    for user in users[4..].iter().cycle().take(40) {
        let (user, to) = (user.clone(), bob.address.clone());
        never_end.spawn(async move {
            let mut c = begun(&user, &to).await;
            c.send_bytes(own_letter(&user, 1, 8_000_000).as_bytes())
                .await;
            std::future::pending::<()>().await;
        });
    }
    // The bodies and the letters to be sent are there.
    these_wait(mail, 100 + 40).await;
    for user in users.iter().cycle().take(40) {
        let user = user.clone();
        never_end.spawn(async move {
            loop {
                let mut c = Line::imap_as(&user).await;
                c.send_bytes(b"a1 APPEND INBOX {24000000+}\r\n").await;
                c.send_bytes(&vec![b'x'; 23_999_999]).await;
                // It lacks its last byte, so anything that the server says refuses it.
                assert!(c.is_silent().await, "refused: {}", c.line().await);
                let said = c.hang_up().await;
                assert!(said.is_empty(), "refused: {said}");
            }
        });
    }

    // What others do in earnest.
    let large = Load {
        text: Text::Ordinary,
        letters: 16,
        size: 24_000_000,
    };
    let words = Load {
        text: Text::Noise,
        letters: 60,
        size: 1 << 20,
    };
    let ann = &mailboxes(mail, "ann", 1).await[0];
    let zoe = &mailboxes(mail, "zoe", 1).await[0];
    let go_on = async {
        for n in 0..5 {
            others_go_on(&bob, &format!("everything at once, {n}")).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    };
    let sent = async {
        let mut c = begun(zoe, &bob.address).await;
        let text = letter(Text::Ordinary, 5, 5_000_000);
        let text = text.replacen("a@elsewhere.example", &zoe.address, 1);
        let said = c.smtp(&format!("{text}\r\n.")).await;
        assert!(said.starts_with("250"), "{said}");
    };
    tokio::join!(
        large.stored(ann, large.letters),
        words.delivered(zoe),
        go_on,
        sent
    );
    keeps_to_it(&watch, "everything at once");
    assert_eq!(never_end.len(), 80);
    assert!(never_end.try_join_next().is_none(), "one has ended");
    never_end.shutdown().await;
    // The first ones are the reports.
    for c in &mut dav_open[..8] {
        let start = c.read_some().await;
        let line = String::from_utf8_lossy(&start[..start.len().min(12)]);
        assert_eq!(line, "HTTP/1.1 207");
    }
    drop(dav_open);
    words.found(zoe, Duration::from_secs(300)).await;
    keeps_to_it(&watch, "everything at once, and found");
}

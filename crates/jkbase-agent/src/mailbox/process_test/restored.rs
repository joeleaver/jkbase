//! All steps after a restore on the real program, in the order of the host's driver
//! (`jkbase-server/src/mail_vm/after_restore.rs`), which can't run here: its calls are made one by one.
//! That the host lets no client near the VM before the end is shown there, on that driver.

use super::harness::*;
use super::hold::{BOB, FRIEND, make_old, relay, room, send, waiting, waits_for};
use super::management::{Way, account_id, mailbox_id, signs_in, wanted};
use jkbase_mail_admin::{
    Access, AllMailboxes, OutsideLetter, Wanted, add_password, cancel_outside, reconcile,
    renew_inside,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const ALICE: &str = "alice@customer.example";
const KIM: &str = "kim@customer.example";

fn with(n: u32, address: &str, passwords: &[&str]) -> Wanted {
    Wanted {
        passwords: passwords.iter().map(|p| p.to_string()).collect(),
        ..wanted(n, address, &[], Access::Open)
    }
}

async fn password(mail: &Mail, n: u32, address: &str, tag: &str) -> Mailbox {
    let account = account_id(mail, n).await;
    let way = Way::whole();
    let made = add_password(&way.client(mail), &mailbox_id(n), &account, tag).await;
    Mailbox {
        address: address.into(),
        account_id: account,
        password: made.expect("made").expose().into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Stalwart layer and a network namespace: tools/stalwart/process-test.sh"]
async fn the_whole_run_after_a_restore() {
    let mut mail = Mail::new();
    mail.prepare().await.unwrap();
    mail.serve().await;
    let way = Way::whole();
    let before = [with(1, ALICE, &[]), with(2, BOB, &[])];
    let made = reconcile(&way.client(&mail), &before, |_| None).await;
    assert!(made.broken.is_none() && made.refused.is_empty(), "{made:?}");
    let phone = password(&mail, 1, ALICE, "phone").await;
    let stolen = password(&mail, 1, ALICE, "stolen").await;
    let bob = password(&mail, 2, BOB, "laptop").await;
    let relay = relay().await;
    send(&phone, "arrived", &[BOB]).await;
    mail.brings(&bob, "Subject: arrived").await;
    // In the copy's queue: one for outside, and one for Bob, whose mailbox is full.
    room(&mail, &bob, 1).await;
    send(&phone, "outside", &[FRIEND]).await;
    send(&phone, "waited", &[BOB]).await;
    for (to, all) in [(FRIEND, [FRIEND]), (BOB, [BOB])] {
        for n in 0.. {
            let is = waits_for(&mail, &all).await["recipients"][to]["status"]["@type"].clone();
            if is == "TemporaryFailure" {
                break;
            }
            assert!(n < 80, "{to}: {is}");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    mail.stop().await;

    // Put back: the stolen password was revoked and Kim's mailbox made after the copy.
    let now = std::time::UNIX_EPOCH.elapsed().unwrap();
    let restored_at = now.as_micros() as u64;
    mail.facts.restored_at = Some(restored_at);
    mail.facts.hold_queue = true;
    mail.prepare().await.unwrap();
    let came = relay.load(Ordering::Relaxed);
    assert!(came > 0, "the relay was asked while nothing was held");
    mail.serve().await;
    assert!(signs_in(&stolen).await, "it came back with the copy");
    // As old as a copy's are, and a held start finds them so.
    for all in [FRIEND, BOB] {
        make_old(&mail, &[all], true).await;
    }
    mail.stop().await;
    mail.prepare().await.unwrap();
    mail.serve().await;

    // The accounts.
    let client = way.client(&mail);
    let kim = Wanted {
        account_id: Some("i9999".into()),
        ..with(3, KIM, &[])
    };
    let table = [with(1, ALICE, &["phone"]), with(2, BOB, &["laptop"]), kim];
    let report = reconcile(&client, &table, |_| None).await;
    assert!(
        report.broken.is_none() && report.refused.is_empty() && report.lost.is_empty(),
        "{report:?}"
    );
    assert_eq!(report.remade, [mailbox_id(3)], "{report:?}");
    assert_eq!((report.shut.len(), report.strangers_in), (3, 0));
    assert!(!signs_in(&stolen).await);

    // Its queue, twice: what a task of the server's own queues meanwhile goes by the second.
    let all = AllMailboxes::of_rows(table.map(Ok::<_, ()>)).unwrap();
    let mut listed = Vec::new();
    let mut renewed = Vec::new();
    for _ in 0..2 {
        let list = |letters: Arc<Vec<OutsideLetter>>| {
            listed.extend(letters.to_vec());
            std::future::ready(Ok(()))
        };
        let done = cancel_outside(&client, &all, restored_at, list).await;
        assert_eq!(done.unwrap().parked, 0);
        let now = chrono::Utc::now();
        renewed.push(renew_inside(&client, &all, now).await.unwrap());
    }
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(
        (&listed[0].from[..], &listed[0].to[..]),
        (ALICE, &[FRIEND.to_string()][..])
    );
    assert_eq!(renewed[1], 0, "{renewed:?}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(waiting(&mail).await.len(), 1, "Bob's, still held");
    assert_eq!(letters(&bob).await.len(), 1);

    // Through.
    mail.stop().await;
    mail.facts.hold_queue = false;
    mail.prepare().await.unwrap();
    mail.serve().await;
    assert!(signs_in(&phone).await && !signs_in(&stolen).await);
    mail.brings(&bob, "Subject: waited").await;
    mail.brings(&bob, "Subject: arrived").await;
    send(&phone, "since", &[BOB]).await;
    mail.brings(&bob, "Subject: since").await;
    assert!(waiting(&mail).await.is_empty());
    assert_eq!(relay.load(Ordering::Relaxed), came, "nothing went out");
    assert!(letters(&phone).await.is_empty(), "no notice of any kind");
    mail.stop().await;
}

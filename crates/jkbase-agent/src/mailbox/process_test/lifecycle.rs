//! What happens around serving: the first boot, starts after it, a new secret, a restore.

use super::harness::*;
use hyper::StatusCode;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

/// Design §3.3: a crash at any moment of the first boot costs nothing but doing it again.
pub async fn first_boot_survives_being_cut_short_and_is_done_once(mail: &mut Mail) {
    for after in [150, 500] {
        let mail = &*mail;
        let cut = crate::mailbox::first_boot::prepare(&mail.facts, &mail.paths, |m| async move {
            let child = mail.launch(&m)?;
            let pid = child.id().unwrap() as libc::pid_t;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(after)).await;
                // SAFETY: our own child, which nobody waits for before this ends it.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            });
            Ok(child)
        });
        let e = cut.await.expect_err("killed before it was done");
        println!("cut short after {after} ms: {e:#}");
    }
    let before = mail.launches.get();
    if let Err(e) = mail.prepare().await {
        panic!("first boot: {e:#}\n{}", mail.log());
    }
    mail.prepare().await.unwrap();
    assert_eq!(
        mail.launches.get() - before,
        1,
        "the second time is nothing"
    );

    // Applied over themselves, the settings are what they were, object for object.
    let once = mail.dump().await;
    std::fs::remove_dir_all(&mail.paths.state_dir).unwrap();
    mail.prepare().await.unwrap();
    assert_same(&once, &mail.dump().await);
}

/// The recovery administrator's password is random, so its beginning may be that of a hash.
pub async fn any_recovery_password_lets_in(mail: &mut Mail) {
    for start in [
        "_",
        "-",
        "$",
        "$1$",
        "$6$",
        "$argon2id$",
        "{",
        "{SHA}",
        "{PLAIN}",
    ] {
        let password = format!("{start}0123456789-0123456789");
        assert!(!mail.dump_as(&password).await["x:Role"].is_null());
    }
}

/// A start that can't work says so at once, and the next one isn't held back by it.
pub async fn a_refused_recovery_administrator_is_an_error_at_once(mail: &mut Mail) {
    let began = std::time::Instant::now();
    let mail = &*mail;
    let refused =
        crate::mailbox::first_boot::prepare(&mail.facts, &mail.paths, |mut m| async move {
            m.env
                .insert("STALWART_RECOVERY_ADMIN".into(), "admin:another".into());
            mail.launch(&m)
        });
    let e = format!("{:#}", refused.await.expect_err("not its administrator"));
    assert!(e.contains("refuses its recovery administrator"), "{e}");
    assert!(began.elapsed() < WAIT, "{:?}", began.elapsed());
    mail.prepare().await.unwrap();
}

fn assert_same(before: &BTreeMap<String, Value>, after: &BTreeMap<String, Value>) {
    let mut changed = String::new();
    for (kind, was) in before {
        let is = &after[kind];
        if was != is {
            changed += &format!("{kind}\n  was {was}\n  is  {is}\n");
        }
    }
    assert!(changed.is_empty(), "changed:\n{changed}");
}

/// The spam rules there are: the layer's, and our own one.
pub const RULES: usize = 66 + 1;

/// Stalwart fills a kind it finds empty with its defaults at each normal start: open listeners,
/// roles, routes to anywhere. After normal starts all settings are still ours.
pub async fn no_default_is_back(mail: &mut Mail, fresh: &BTreeMap<String, Value>) {
    mail.wait_for_rules(RULES).await;
    let mut now = mail.dump().await;
    let loaded = now.remove("x:SpamRule").unwrap();
    assert_eq!(loaded.as_array().unwrap().len(), RULES);
    let mut fresh = fresh.clone();
    fresh.remove("x:SpamRule");
    // It makes itself a key for links to its public pages, so this one is stored now. The pages
    // are still off.
    fresh.remove("x:CalendarScheduling");
    let scheduling = now.remove("x:CalendarScheduling").unwrap();
    for page in ["bookingEnable", "pollEnable", "httpRsvpEnable"] {
        assert_eq!(scheduling[0][page], false, "{page}");
    }
    assert_same(&fresh, &now);
    for kind in ["x:HttpLookup", "x:SpamDnsblServer", "x:AcmeProvider"] {
        assert_eq!(now[kind], json!([]), "{kind}");
    }
}

/// The metadata image has a new management secret: the disk's old one is worth nothing.
pub async fn a_new_secret_replaces_the_old(mail: &mut Mail, user: &Mailbox) {
    let old = mail.host_login();
    mail.facts.admin_secret = "second-secret-of-the-host-9876543210".into();
    mail.prepare().await.unwrap();
    mail.serve().await;
    let call = || jmap(HOST, Some((&old.0, &old.1)), "x:Domain/get", json!({}));
    assert_eq!(call().await.0, StatusCode::UNAUTHORIZED);
    mail.manage("x:Domain/get", json!({})).await;
    // Mailboxes and their passwords are as they were.
    Line::imap_as(user).await;
    mail.stop().await;
}

/// Design §7: after a disk is put back from a copy, no client may trust what it has cached.
pub async fn a_restore_makes_clients_start_over_once(mail: &mut Mail, user: &Mailbox) {
    async fn uid_validity(mail: &mut Mail, user: &Mailbox) -> String {
        mail.serve().await;
        let said = Line::imap_as(user).await.imap("SELECT INBOX").await;
        mail.stop().await;
        let (_, rest) = said.split_once("UIDVALIDITY ").expect("a UIDVALIDITY");
        rest.split(']').next().unwrap().to_string()
    }
    let before = uid_validity(mail, user).await;
    let now = std::time::UNIX_EPOCH.elapsed().unwrap();
    mail.facts.restored_at = Some(now.as_micros() as u64);
    let launches = mail.launches.get();
    mail.prepare().await.unwrap();
    mail.prepare().await.unwrap();
    assert_eq!(mail.launches.get() - launches, 1, "once per restore");
    assert_ne!(uid_validity(mail, user).await, before);
}

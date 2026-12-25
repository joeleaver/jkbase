//! App passwords as the host makes and ends them (design §4.4), on the real program.

use super::harness::*;
use super::management::*;
use jkbase_mail_admin::{Access, Wanted, add_password, remove_password};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// As many as the host allows a mailbox (§4.4).
const MOST: usize = 20;

const JUDY: (u32, &str) = (21, "judy@f.example");
const KEN: (u32, &str) = (22, "ken@f.example");

fn tag(n: usize) -> String {
    format!("pw-{n:032x}")
}

/// Judy and Ken, with these app passwords listed.
fn table(judy: &[String], ken: &[String]) -> Vec<Wanted> {
    let with = |(n, address): (u32, &str), tags: &[String]| Wanted {
        passwords: tags.to_vec(),
        ..wanted(n, address, &[], Access::Open)
    };
    vec![with(JUDY, judy), with(KEN, ken)]
}

/// The tags the program has for an account.
async fn tags(mail: &Mail, account: &str) -> BTreeSet<String> {
    let all = json!({"accountId": account, "ids": null, "properties": ["id", "description"]});
    let all = mail.manage("x:AppPassword/get", all).await;
    let list = all["list"].as_array().unwrap().iter();
    let tag = |p: &Value| p["description"].as_str().unwrap().to_string();
    list.map(tag).collect()
}

fn set<'a>(tags: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    tags.into_iter().cloned().collect()
}

struct Person {
    n: u32,
    address: &'static str,
    account: String,
}

impl Person {
    async fn of(mail: &Mail, (n, address): (u32, &'static str)) -> Self {
        let account = account_id(mail, n).await;
        Self {
            n,
            address,
            account,
        }
    }

    /// As the host makes one.
    async fn make(&self, mail: &Mail, tag: &str) -> Mailbox {
        let way = Way::whole();
        let (client, id) = (way.client(mail), mailbox_id(self.n));
        let made = add_password(&client, &id, &self.account, tag).await;
        Mailbox {
            address: self.address.into(),
            account_id: self.account.clone(),
            password: made.expect("made").expose().into(),
        }
    }
}

pub async fn the_hosts_app_passwords_begin_and_end_when_it_says(mail: &mut Mail) {
    settle(mail, &table(&[], &[]), &[]).await;
    let judy = Person::of(mail, JUDY).await;
    let ken = Person::of(mail, KEN).await;
    let mut secrets = Vec::new();

    // As many as a mailbox may have, and each lets in.
    let tags_of_judy: Vec<String> = (0..MOST).map(tag).collect();
    let mut hers = Vec::new();
    for tag in &tags_of_judy {
        hers.push(judy.make(mail, tag).await);
    }
    let kens = tag(100);
    let his = ken.make(mail, &kens).await;
    secrets.extend(hers.iter().chain([&his]).map(|m| m.password.clone()));
    assert_eq!(secrets.iter().collect::<BTreeSet<_>>().len(), MOST + 1);
    for user in hers.iter().chain([&his]) {
        assert!(signs_in(user).await);
    }
    assert_eq!(tags(mail, &judy.account).await, set(&tags_of_judy));
    let kens = [kens];
    let report = settle(mail, &table(&tags_of_judy, &kens), &[]).await;
    assert_eq!((report.changes, report.lost.len()), (0, 0), "{report:?}");
    assert_eq!(report.shut.len(), 2, "{report:?}");

    // Another's account gets none, whatever number the host has for it.
    let way = Way::whole();
    let wrong = add_password(&way.client(mail), &mailbox_id(KEN.0), &judy.account, "no").await;
    assert!(wrong.is_err());
    assert_eq!(tags(mail, &judy.account).await, set(&tags_of_judy));

    // One goes, which the program has just let in: it is out by the end of the run, and no other.
    let kept = &tags_of_judy[1..];
    settle(mail, &table(kept, &kens), &[]).await;
    assert!(!signs_in(&hers[0]).await, "revoked");
    let dav = "/dav/cal/judy%40f.example/";
    let a = http(CLIENT, Some(hers[0].login()), "PROPFIND", dav, &[], "").await;
    assert!(a.status.is_client_error(), "{}", a.status);
    assert!(signs_in(&hers[1]).await && signs_in(&his).await);

    // One the host lists and the program hasn't.
    let missing = [kept, &[tag(200)]].concat();
    let report = once(mail, &table(&missing, &kens), None, &[]).await;
    assert_eq!(report.lost, [(mailbox_id(JUDY.0), tag(200))], "{report:?}");

    // The same after a start.
    mail.stop().await;
    mail.serve().await;
    assert!(!signs_in(&hers[0]).await, "revoked, after a start");
    assert!(signs_in(&hers[1]).await && signs_in(&his).await);
    assert_eq!(tags(mail, &judy.account).await, set(kept));

    // Suspended, all are out but stay; back, they let in again.
    let mut suspended = table(kept, &kens);
    suspended[0].access = Access::Suspended;
    let report = settle(mail, &suspended, &[]).await;
    assert!(report.shut.contains(&mailbox_id(JUDY.0)), "{report:?}");
    assert!(!signs_in(&hers[1]).await && signs_in(&his).await);
    settle(mail, &table(kept, &kens), &[]).await;
    assert!(signs_in(&hers[1]).await);

    settle(mail, &table(&[], &kens), &[]).await;
    assert!(!signs_in(&hers[1]).await && signs_in(&his).await);
    assert!(tags(mail, &judy.account).await.is_empty());
    let log = mail.log();
    assert!(!secrets.iter().any(|s| log.contains(s)), "in the log");
}

/// A run that ends what one revoked, and what nobody lists, broken off at each of its calls.
pub async fn a_cut_run_never_calls_a_way_in_shut_that_is_open(mail: &Mail) {
    settle(mail, &table(&[], &[]), &[]).await;
    let judy = Person::of(mail, JUDY).await;
    let ken = Person::of(mail, KEN).await;
    let mut n = 1000;
    for how in [Cut::Unsent, Cut::Unheard] {
        let (mut at, mut said_shut) = (1, 0);
        loop {
            n += 10;
            let names = [tag(n), tag(n + 1), tag(n + 2), tag(n + 3)];
            let stays = judy.make(mail, &names[0]).await;
            let first = judy.make(mail, &names[1]).await;
            let second = judy.make(mail, &names[2]).await;
            let kens = ken.make(mail, &names[3]).await;
            for user in [&stays, &first, &second, &kens] {
                assert!(signs_in(user).await);
            }
            let after = table(&names[..1], &[]);
            let cut = once(mail, &after, Some((at, how)), &[]).await;
            let mut out = Vec::new();
            for (who, gone) in [(JUDY.0, &[&first, &second][..]), (KEN.0, &[&kens][..])] {
                if cut.shut.contains(&mailbox_id(who)) {
                    said_shut += 1;
                    out.extend(gone);
                }
            }
            assert!(none_signs_in(&out).await, "{how:?} at {at}: {cut:?}");
            let through = cut.broken.is_none();
            assert!(!through || cut.shut.len() == 2, "{cut:?}");
            let next = settle(mail, &after, &[]).await;
            assert_eq!(next.shut.len(), 2, "{how:?} at {at}: {next:?}");
            assert!(next.lost.is_empty(), "{how:?} at {at}: {next:?}");
            let gone = none_signs_in(&[&first, &second, &kens]).await;
            assert!(gone, "{how:?} at {at}");
            assert!(signs_in(&stays).await, "{how:?} at {at}");
            assert_eq!(tags(mail, &judy.account).await, set(&names[..1]));
            assert!(tags(mail, &ken.account).await.is_empty());
            if through {
                break;
            }
            at += 1;
        }
        println!("{how:?}: passwords ended at each of {} calls", at - 1);
        assert!(at > 8 && said_shut > 2, "that is no whole run");
    }
}

/// Making one, and undoing it, broken off at each call: the next run leaves none behind.
pub async fn one_made_by_halves_is_gone_after_the_next_run(mail: &Mail) {
    settle(mail, &table(&[], &[]), &[]).await;
    let judy = Person::of(mail, JUDY).await;
    let mut left = 0;
    for how in [Cut::Unsent, Cut::Unheard] {
        for at in 1.. {
            let way = Way::cut(at, how);
            let id = mailbox_id(judy.n);
            let made = add_password(&way.client(mail), &id, &judy.account, &tag(at)).await;
            left += tags(mail, &judy.account).await.len();
            let whole = made.is_ok();
            assert_eq!(whole, at > 2, "it is two calls");
            settle(mail, &table(&[], &[]), &[]).await;
            assert!(tags(mail, &judy.account).await.is_empty(), "{how:?} {at}");
            if whole {
                break;
            }
        }
        for at in 1.. {
            let user = judy.make(mail, &tag(at)).await;
            assert!(signs_in(&user).await);
            let way = Way::cut(at, how);
            let undone = remove_password(&way.client(mail), &judy.account, &tag(at)).await;
            if undone.is_ok() {
                assert!(!signs_in(&user).await, "{how:?} at {at}: said to be gone");
            }
            let whole = undone.is_ok();
            settle(mail, &table(&[], &[]), &[]).await;
            assert!(!signs_in(&user).await, "{how:?} at {at}");
            if whole {
                assert_eq!(at, 4, "it is three calls");
                break;
            }
        }
    }
    // Each whole one, and the one whose answer was lost.
    assert_eq!(left, 3);
}

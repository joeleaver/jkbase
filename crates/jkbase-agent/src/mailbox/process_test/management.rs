//! The host's client and reconcile logic (design §8.1, §8.2), as `jkbase-server` runs them.

use super::harness::*;
use anyhow::bail;
use jkbase_common::mailbox::*;
use jkbase_mail_admin::{Access, Client, Dial, Report, Wanted, reconcile, vm_quota};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// How a call ends that the host doesn't get through.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cut {
    /// It never got there.
    Unsent,
    /// It was done, and the answer is lost.
    Unheard,
}

/// The way to the VM, broken at one call.
pub struct Way {
    calls: AtomicUsize,
    cut: Option<(usize, Cut)>,
}

pub struct Stream {
    inner: TcpStream,
    deaf: bool,
}

impl Way {
    pub fn whole() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            cut: None,
        }
    }

    /// Broken at the `at`th call, from 1.
    pub fn cut(at: usize, how: Cut) -> Self {
        Self {
            cut: Some((at, how)),
            ..Self::whole()
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }

    pub fn client(&self, mail: &Mail) -> Client<&Self> {
        Client::new(self, &mail.facts.admin_secret)
    }
}

impl Dial for &Way {
    type Stream = Stream;
    async fn dial(&self) -> anyhow::Result<Stream> {
        let call = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
        let cut = self.cut.filter(|(at, _)| *at == call).map(|(_, how)| how);
        if cut == Some(Cut::Unsent) {
            bail!("cut");
        }
        Ok(Stream {
            inner: connect(HOST, HTTP_PORT).await?,
            deaf: cut.is_some(),
        })
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // Once it answers, it has done it.
        ready!(Pin::new(&mut self.inner).poll_read(cx, buf))?;
        Poll::Ready(match self.deaf {
            true => Err(io::ErrorKind::ConnectionReset.into()),
            false => Ok(()),
        })
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// The deletion of every mailbox that is deleted, if a test doesn't say otherwise.
const DELETION: u64 = 100;

pub fn mailbox_id(n: u32) -> String {
    format!("mb-{n:032x}")
}

pub fn wanted(n: u32, address: &str, aliases: &[&str], access: Access) -> Wanted {
    Wanted {
        id: mailbox_id(n),
        address: address.into(),
        aliases: aliases.iter().map(|a| a.to_string()).collect(),
        quota_bytes: 10 << 20,
        access,
        account_id: None,
        passwords: Vec::new(),
        deletion: match access {
            Access::Deleted | Access::Purge => DELETION,
            _ => 0,
        },
    }
}

/// One run, with the way there as it is; `purged` are on record as purged, for [`DELETION`].
pub async fn once(
    mail: &Mail,
    table: &[Wanted],
    cut: Option<(usize, Cut)>,
    purged: &[u32],
) -> Report {
    let way = Way {
        cut,
        ..Way::whole()
    };
    let client = way.client(mail);
    let was_purged = |id: &str| {
        let mut purged = purged.iter();
        purged.any(|n| mailbox_id(*n) == id).then_some(DELETION)
    };
    reconcile(&client, table, was_purged).await
}

/// A run that gets to its end, and another that finds nothing left to do.
pub async fn settle(mail: &Mail, table: &[Wanted], purged: &[u32]) -> Report {
    let first = once(mail, table, None, purged).await;
    assert!(first.broken.is_none(), "{first:?}");
    let again = once(mail, table, None, purged).await;
    assert!(again.broken.is_none(), "{again:?}");
    assert_eq!(again.changes, 0, "after {first:?}: {again:?}");
    first
}

/// The accounts and domains there are, by address and without the ids the program gave them, or the
/// numbers of deletions.
async fn state(mail: &Mail) -> BTreeMap<String, Value> {
    let domains = mail.manage("x:Domain/get", json!({})).await;
    let domains: BTreeMap<&str, &str> = (domains["list"].as_array().unwrap().iter())
        .map(|d| (d["id"].as_str().unwrap(), d["name"].as_str().unwrap()))
        .collect();
    let address = |o: &Value| {
        let domain = domains[o["domainId"].as_str().unwrap()];
        format!("{}@{domain}", o["name"].as_str().unwrap())
    };
    let mut out = BTreeMap::new();
    let accounts = mail.manage("x:Account/get", json!({})).await;
    for account in accounts["list"].as_array().unwrap() {
        let aliases = account["aliases"].as_object().unwrap().values();
        let alias = |a: &Value| match a["enable"] == true {
            true => address(a),
            false => format!("{} (off)", address(a)),
        };
        let aliases: BTreeSet<String> = aliases.map(alias).collect();
        let mut kept = json!({ "aliases": aliases });
        for field in ["description", "permissions", "quotas", "roles"] {
            kept[field] = account[field].clone();
        }
        if let Some(said) = account["description"].as_str() {
            let n = |c: char| c.is_ascii_digit();
            let marked = said.contains("deleted ");
            kept["description"] = if marked {
                said.trim_end_matches(n)
            } else {
                said
            }
            .into();
        }
        out.insert(address(account), kept);
    }
    out.extend(domains.values().map(|d| (d.to_string(), Value::Null)));
    out
}

async fn account_of(mail: &Mail, n: u32) -> Option<Value> {
    let accounts = mail.manage("x:Account/get", json!({})).await;
    let tag = format!("jkbase {}", mailbox_id(n));
    let list = accounts["list"].as_array().unwrap();
    let says = |a: &&Value| {
        a["description"]
            .as_str()
            .is_some_and(|d| d.starts_with(&tag))
    };
    list.iter().find(says).cloned()
}

pub async fn account_id(mail: &Mail, n: u32) -> String {
    let account = account_of(mail, n).await.expect("an account");
    account["id"].as_str().unwrap().into()
}

/// By hand, as nobody should.
async fn change(mail: &Mail, account: &str, fields: Value) {
    let arguments = json!({"update": {account: fields}});
    mail.manage("x:Account/set", arguments).await;
}

/// What LMTP says to a letter for `to` from outside.
async fn deliver(to: &str, subject: &str) -> String {
    let mut c = Line::open(HOST, LMTP_PORT).await;
    c.smtp_answer().await;
    c.smtp("LHLO edge").await;
    c.smtp("MAIL FROM:<someone@elsewhere.example>").await;
    let said = c.smtp(&format!("RCPT TO:<{to}>")).await;
    if !said.starts_with("250") {
        return said;
    }
    c.smtp("DATA").await;
    let letter = format!("From: someone@elsewhere.example\r\nSubject: {subject}\r\n\r\nHello\r\n.");
    c.smtp(&letter).await
}

pub async fn signs_in(user: &Mailbox) -> bool {
    let mut c = Line::open(CLIENT, IMAP_PORT).await;
    c.line().await;
    let (name, password) = user.login();
    let said = c.imap(&format!("LOGIN {name} {password}")).await;
    let mut c = Line::open(CLIENT, SUBMISSION_PORT).await;
    c.smtp_answer().await;
    c.smtp("EHLO laptop").await;
    let smtp = c.smtp(&format!("AUTH PLAIN {}", plain(user))).await;
    let imap = said.contains("a1 OK");
    assert_eq!(imap, smtp.starts_with("235"), "{said}{smtp}");
    imap
}

/// All at once: the program takes seconds over each no.
pub async fn none_signs_in(users: &[&Mailbox]) -> bool {
    let tries = futures_util::future::join_all(users.iter().map(|u| signs_in(u)));
    !tries.await.contains(&true)
}

fn before() -> Vec<Wanted> {
    vec![
        wanted(
            1,
            "alice@a.example",
            &["al@a.example", "al@b.example"],
            Access::Open,
        ),
        wanted(2, "bob@a.example", &[], Access::Suspended),
        wanted(3, "carol@a.example", &["c@a.example"], Access::Open),
        wanted(4, "dave@c.example", &[], Access::Open),
        wanted(5, "erin@a.example", &[], Access::Open),
    ]
}

/// Everything at once: two swap their addresses, aliases move, one is suspended, one opened, one
/// deleted, one purged with its domain, and one is new on a new domain.
fn after() -> Vec<Wanted> {
    let mut table = vec![
        wanted(1, "bob@a.example", &[], Access::Suspended),
        wanted(2, "alice@a.example", &["al@a.example"], Access::Open),
        wanted(3, "carol@a.example", &["c@a.example"], Access::Deleted),
        wanted(4, "dave@c.example", &[], Access::Purge),
        wanted(5, "erin@a.example", &["al@b.example"], Access::Open),
        wanted(6, "frank@d.example", &[], Access::Open),
    ];
    table[4].quota_bytes = 20 << 20;
    table
}

/// `before()` again, `n` rounds on: who is deleted in `after()` was `n` times, and came back.
fn before_round(n: u64) -> Vec<Wanted> {
    let mut table = before();
    table[2].deletion = DELETION + n;
    // One that `after()` made: its time is up, for the same end each round.
    table.push(wanted(6, "frank@d.example", &[], Access::Purge));
    table
}

fn after_round(n: u64) -> Vec<Wanted> {
    let mut table = after();
    table[2].deletion = DELETION + n + 1;
    table
}

pub async fn a_run_cut_anywhere_is_made_good_by_the_next(mail: &Mail) {
    let first = settle(mail, &before_round(0)[..5], &[]).await;
    assert_eq!(first.applied.len(), 5, "{first:?}");
    let start = state(mail).await;
    let mut ids = Vec::new();
    for n in [1, 2, 3, 5] {
        ids.push(account_id(mail, n).await);
    }
    assert!(
        deliver("alice@a.example", "keepsake")
            .await
            .starts_with("250")
    );

    let report = settle(mail, &after_round(0), &[]).await;
    assert_eq!(report.gone, [mailbox_id(4)], "{report:?}");
    assert!(
        report.refused.is_empty() && report.remade.is_empty(),
        "{report:?}"
    );
    let end = state(mail).await;
    let addresses: Vec<&str> = end.keys().map(String::as_str).collect();
    let should = [
        "a.example",
        "alice@a.example",
        "b.example",
        "bob@a.example",
        "carol@a.example",
        "d.example",
        "erin@a.example",
        "frank@d.example",
        "host@jkbase.internal",
        "jkbase.internal",
        "probe@jkbase.internal",
    ];
    assert_eq!(addresses, should);
    assert_eq!(end["erin@a.example"]["aliases"], json!(["al@b.example"]));
    assert_eq!(end["alice@a.example"]["aliases"], json!(["al@a.example"]));
    let quota = &end["erin@a.example"]["quotas"]["maxDiskQuota"];
    assert_eq!(*quota, vm_quota(20 << 20));

    let mut n = 0;
    for how in [Cut::Unsent, Cut::Unheard] {
        let mut at = 1;
        loop {
            n += 1;
            settle(mail, &before_round(n), &[]).await;
            assert_eq!(state(mail).await, start, "back, before {how:?} at {at}");
            let after = after_round(n);
            let cut = once(mail, &after, Some((at, how)), &[]).await;
            let through = cut.broken.is_none();
            let next = settle(mail, &after, &[]).await;
            assert!(next.refused.is_empty(), "{how:?} at {at}: {next:?}");
            assert!(next.gone == [mailbox_id(4)], "{how:?} at {at}: {next:?}");
            assert_eq!(state(mail).await, end, "{how:?} at {at}");
            if through {
                break;
            }
            at += 1;
        }
        println!("{how:?}: the same end for each of {} calls", at - 1);
        assert!(at > 15, "that is no whole run");
    }
    // Nobody's account was made again on the way.
    for (n, id) in [1, 2, 3, 5].into_iter().zip(ids) {
        assert_eq!(account_id(mail, n).await, id);
    }
    let mut table = after_round(n);
    table[0].access = Access::Open;
    settle(mail, &table, &[]).await;
    let account_id = account_id(mail, 1).await;
    let first = Mailbox {
        address: "bob@a.example".into(),
        password: mail.app_password(&account_id).await,
        account_id,
    };
    mail.brings(&first, "Subject: keepsake").await;
}

/// `after()` holds, and somebody changes the program's own data.
pub async fn what_was_changed_by_hand_is_put_right(mail: &Mail) {
    // Later than any round of the test before.
    let mut table = after_round(1000);
    table.remove(3);
    settle(mail, &table, &[]).await;
    let end = state(mail).await;
    let mut id = BTreeMap::new();
    for w in &mut table {
        let n = u32::from_str_radix(&w.id[3..], 16).unwrap();
        let account = account_id(mail, n).await;
        w.account_id = Some(account.clone());
        id.insert(n, account);
    }
    let domains = mail.manage("x:Domain/get", json!({})).await;
    let domain = |name: &str| {
        let list = domains["list"].as_array().unwrap();
        list.iter().find(|d| d["name"] == name).unwrap()["id"].clone()
    };
    let (a, d) = (domain("a.example"), domain("d.example"));
    let alias = |name: &str| json!({"name": name, "domainId": a, "enable": true});

    type Edits<'a> = Vec<(u32, Value)>;
    let cases: Vec<(&str, Edits)> = vec![
        ("renamed", vec![(5, json!({"name": "eve"}))]),
        ("on another domain", vec![(5, json!({"domainId": d}))]),
        (
            "two swapped",
            vec![
                (1, json!({"name": "aside"})),
                (2, json!({"name": "bob", "aliases": {}})),
                (1, json!({"name": "alice"})),
            ],
        ),
        (
            "an alias moved",
            vec![
                (2, json!({"aliases": {}})),
                (5, json!({"aliases": {"0": alias("al")}})),
            ],
        ),
        (
            "another's address as an alias",
            vec![
                (2, json!({"name": "aside"})),
                (
                    6,
                    json!({"aliases": {"0": alias("alice"), "1": alias("x")}}),
                ),
            ],
        ),
        (
            "an alias switched off",
            vec![(
                2,
                json!({"aliases": {"0": {"name": "al", "domainId": a, "enable": false}}}),
            )],
        ),
        (
            "opened",
            vec![
                (1, json!({"permissions": {"@type": "Inherit"}})),
                // Deleted, and it still says so.
                (3, json!({"permissions": {"@type": "Inherit"}})),
            ],
        ),
        (
            "closed",
            vec![(
                5,
                json!({"permissions": {"@type": "Merge", "enabledPermissions": {},
                    "disabledPermissions": {"emailSend": true}}}),
            )],
        ),
        ("nobody's", vec![(5, json!({"description": null}))]),
        ("without a limit", vec![(5, json!({"quotas": {}}))]),
        (
            "with another role",
            vec![(5, json!({"roles": {"@type": "Custom", "roleIds": {}}}))],
        ),
    ];
    for (what, edits) in cases {
        for (n, fields) in edits {
            change(mail, &id[&n], fields).await;
        }
        assert_ne!(state(mail).await, end, "{what}: changes something");
        let report = settle(mail, &table, &[]).await;
        assert!(report.refused.is_empty(), "{what}: {report:?}");
        assert!(report.remade.is_empty(), "{what}: {report:?}");
        assert_eq!(report.applied.len(), 5, "{what}: {report:?}");
        assert_eq!(state(mail).await, end, "{what}");
    }

    // The domain takes everything, under a second name too.
    let more = json!({"catchAllAddress": "erin@a.example", "aliases": {"z.example": true},
        "allowRelaying": true, "dkimManagement": {"@type": "Automatic"}});
    let edit = json!({"update": {a.as_str().unwrap(): more}});
    mail.manage("x:Domain/set", edit).await;
    assert_eq!(settle(mail, &table, &[]).await.changes, 1);

    // Destroyed: made again, and the host is told.
    let arguments = json!({"destroy": [id[&5]]});
    mail.manage("x:Account/set", arguments).await;
    let report = settle(mail, &table, &[]).await;
    assert_eq!(report.remade, [mailbox_id(5)], "{report:?}");
    assert_eq!(state(mail).await, end);
    let made = account_id(mail, 5).await;

    // An account that names a mailbox the host doesn't know may hold that one's mail, whatever its
    // address: it isn't taken over, and not destroyed. Nobody signs in to it.
    let other = format!("jkbase {}", mailbox_id(9));
    change(mail, &made, json!({"description": other})).await;
    let report = settle(mail, &table, &[]).await;
    assert_eq!(
        (report.strangers, report.applied.len()),
        (1, 4),
        "{report:?}"
    );
    assert_eq!(report.refused[0].0, mailbox_id(5), "{report:?}");
    let stranger = account_of(mail, 9).await.expect("still there");
    let without = &stranger["permissions"]["disabledPermissions"];
    assert_eq!(*without, json!({"authenticate": true}), "{stranger}");
    // The host has it on record as purged: it goes only if it carries that deletion.
    let report = settle(mail, &table, &[9]).await;
    assert_eq!(report.strangers, 1, "{report:?}");
    let marked = format!("{other} deleted {DELETION}");
    change(mail, &made, json!({"description": marked})).await;
    let report = settle(mail, &table, &[9]).await;
    assert!(account_of(mail, 9).await.is_none(), "{report:?}");
    assert_eq!(state(mail).await, end);

    // One nobody knows anything of is closed and kept as well, record or not.
    let new = json!({"@type": "User", "name": "mallory", "domainId": a, "credentials": {}});
    let made = mail.manage("x:Account/set", json!({"create": {"a": new}}));
    let made = made.await["created"]["a"]["id"].clone();
    let report = settle(mail, &table, &[1, 2, 3, 4, 5, 6, 9]).await;
    assert_eq!(
        (report.strangers, report.applied.len()),
        (1, 5),
        "{report:?}"
    );
    let kept = &state(mail).await["mallory@a.example"];
    let without = &kept["permissions"]["disabledPermissions"];
    assert_eq!(*without, json!({"authenticate": true}), "{kept}");
    mail.manage("x:Account/set", json!({"destroy": [made]}))
        .await;
}

/// Suspended: takes mail, and nobody signs in. Deleted: neither.
pub async fn a_closed_mailbox_does_as_little_as_it_should(mail: &Mail) {
    let table = |access| {
        let mut both = vec![
            wanted(11, "grace@e.example", &["g@e.example"], access),
            wanted(12, "heidi@e.example", &[], Access::Open),
        ];
        // The one each gets from the harness.
        for w in &mut both {
            w.passwords = vec!["phone".into()];
        }
        both
    };
    // The mailboxes of the tests before go, all by a later deletion than any they had.
    let mut others = after();
    for w in &mut others {
        (w.access, w.deletion) = (Access::Purge, DELETION + 5000);
    }
    assert_eq!(settle(mail, &others, &[]).await.gone.len(), 6);
    let report = settle(mail, &table(Access::Open), &[]).await;
    assert_eq!(
        (report.applied.len(), report.strangers),
        (2, 0),
        "{report:?}"
    );
    let mut users = Vec::new();
    for ((_, account_id), address) in
        (report.applied.into_iter()).zip(["grace@e.example", "heidi@e.example"])
    {
        users.push(Mailbox {
            address: address.into(),
            password: mail.app_password(&account_id).await,
            account_id,
        });
    }
    let [grace, heidi] = &users[..] else {
        panic!("two")
    };
    assert!(signs_in(grace).await);
    assert!(deliver("g@e.example", "one").await.starts_with("250"));
    mail.brings(grace, "Subject: one").await;

    settle(mail, &table(Access::Suspended), &[]).await;
    assert!(!signs_in(grace).await, "suspended");
    let dav = "/dav/cal/grace%40e.example/";
    let a = http(CLIENT, Some(grace.login()), "PROPFIND", dav, &[], "").await;
    assert!(a.status.is_client_error(), "{}", a.status);
    let said = deliver("grace@e.example", "two").await;
    assert!(said.starts_with("250"), "{said}");

    settle(mail, &table(Access::Deleted), &[]).await;
    assert!(!signs_in(grace).await, "deleted");
    // From within the project: the sender is told at once, not after 30 days of trying.
    let mut c = Line::submission_as(heidi).await;
    for command in ["MAIL FROM:<heidi@e.example>", "RCPT TO:<g@e.example>"] {
        let said = c.smtp(command).await;
        assert!(said.starts_with("250"), "{command}: {said}");
    }
    c.smtp("DATA").await;
    let said = c.smtp("From: heidi@e.example\r\nSubject: three\r\n\r\nHello\r\n.");
    let said = said.await;
    assert!(said.starts_with("250"), "{said}");
    mail.brings(heidi, "Subject: Failed to deliver message")
        .await;

    // Back within its time: all is there but what came while it was deleted.
    settle(mail, &table(Access::Open), &[]).await;
    mail.brings(grace, "Subject: two").await;
    assert_eq!(letters(grace).await.len(), 2);

    // A letter that doesn't fit waits, and counts for the mailbox it is for.
    let full = json!({"quotas": {"maxDiskQuota": 1}});
    change(mail, &grace.account_id, full).await;
    let said = deliver("g@e.example", "waits").await;
    assert!(said.starts_with("250"), "{said}");
    let mut used = Vec::new();
    for _ in 0..240 {
        used = once(mail, &table(Access::Open), None, &[]).await.usage;
        if used.iter().any(|u| u.queued_bytes > 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    used.sort_by(|a, b| a.id.cmp(&b.id));
    assert!(
        used[0].used_bytes > 0 && used[0].queued_bytes > 0,
        "{used:?}"
    );
    assert!(
        used[1].used_bytes > 0 && used[1].queued_bytes == 0,
        "{used:?}"
    );

    // A table older than the VM says it is due: its mail stays.
    let old = table(Access::Purge);
    let report = settle(mail, &old, &[11]).await;
    let kept = report.gone.is_empty() && report.refused.len() == 1;
    assert!(kept, "{report:?}");
    assert!(!signs_in(grace).await, "deleted, the table says");
    settle(mail, &table(Access::Open), &[]).await;
    mail.brings(grace, "Subject: two").await;

    // Deleted again, it goes once that is over.
    let mut last = table(Access::Purge);
    last[0].deletion = DELETION + 1;
    let report = settle(mail, &last, &[]).await;
    assert_eq!(report.gone, [mailbox_id(11)], "{report:?}");
    assert!(account_of(mail, 11).await.is_none());
}

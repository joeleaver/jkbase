//! The pairs of `Message-ID`s: whose they are, how many, and how long they stay.

use super::mail_personal::{DAY, JO, X, mail_id, ready, write};
use super::mail_send::{NOW, ok, sender};
use super::*;
use jkbase_common::mail_inbound::MailboxTarget;
use jkbase_common::mail_letter_ids::{MAX_LETTER_ID, MAX_LETTER_IDS};

const ONE: &str = "one@a.example";

fn report(s: &Store, send: &str, to: &[&str], pid: &str, id: Option<&str>, now: u64) {
    let r = s.submitted_letter(send, to, pid, id, now).unwrap();
    assert_eq!(r, ReportOutcome::Applied);
}

/// A letter from jo, written as `id`, that the provider calls `pid`.
fn sent(s: &Store, to: &str, pid: &str, id: &str, now: u64) -> String {
    let send = ok(write(s, JO, &[to], now)).send_id;
    report(s, &send, &[to], pid, Some(id), now);
    send
}

fn target(s: &Store, project: &str) -> MailboxTarget {
    MailboxTarget {
        mbx_id: s.mailbox_plane(project).unwrap().unwrap().mbx_id,
        mailbox_id: "any".into(),
    }
}

fn written(s: &Store, project: &str, pid: &str) -> Option<String> {
    let ids = s.letter_ids_in(&target(s, project), &[pid.to_string()]);
    ids.unwrap().remove(pid)
}

/// What a letter by `send` to its recipients should call `id`.
fn theirs(s: &Store, send: &str, id: &str) -> Option<String> {
    s.letter_ids_out(send, &[id.to_string()])
        .unwrap()
        .remove(id)
}

/// How many rows there are, of the pairs and in all.
fn rows(s: &Store) -> usize {
    let txn = s.db.begin_read().unwrap();
    let t = txn.open_table(MAIL_GLOBAL).unwrap();
    t.range("letter_id:".."letter_id;").unwrap().count()
}

fn count(s: &Store) -> Option<u64> {
    let txn = s.db.begin_read().unwrap();
    let t = txn.open_table(MAIL_GLOBAL).unwrap();
    let n = t.get(format!("letter_id:n:{}", mail_id(s)).as_str());
    n.unwrap()
        .map(|v| String::from_utf8_lossy(v.value()).parse().unwrap())
}

fn set_count(s: &Store, n: u64) {
    let txn = s.db.begin_write().unwrap();
    let key = format!("letter_id:n:{}", mail_id(s));
    txn.open_table(MAIL_GLOBAL)
        .unwrap()
        .insert(key.as_str(), n.to_string().as_bytes())
        .unwrap();
    txn.commit().unwrap();
}

#[test]
fn a_pair_is_made_once_and_works_both_ways() {
    let (_d, s, _) = ready();
    let send = ok(write(&s, JO, &[X], NOW)).send_id;
    for want in [
        ReportOutcome::Applied,
        ReportOutcome::AlreadyDone,
        ReportOutcome::AlreadyDone,
    ] {
        let r = s.submitted_letter(&send, &[X], "p-1", Some(ONE), NOW);
        assert_eq!(r.unwrap(), want);
        assert_eq!((rows(&s), count(&s)), (4, Some(1)));
    }
    // Refused: another letter under the same provider's id.
    let other = ok(write(&s, JO, &[X], NOW)).send_id;
    let r = s.submitted_letter(&other, &[X], "p-1", Some("two@a.example"), NOW);
    assert_eq!(r.unwrap(), ReportOutcome::Rejected);
    assert_eq!(written(&s, "a", "p-1").as_deref(), Some(ONE));
    assert_eq!(theirs(&s, &send, ONE).as_deref(), Some("p-1"));
    for unknown in ["p-2", "", "p-1:", "p"] {
        assert_eq!(written(&s, "a", unknown), None, "{unknown:?}");
    }
    for unknown in ["ONE@a.example", "one@a", ""] {
        assert_eq!(theirs(&s, &send, unknown), None, "{unknown:?}");
    }
    assert_eq!(theirs(&s, "snd_none", ONE), None);
}

#[test]
fn the_right_domains_id_or_the_newest() {
    let (_d, s, _) = ready();
    sent(&s, "x@one.example", "p-1", ONE, NOW);
    sent(&s, "x@two.example", "p-2", ONE, NOW + 1);
    sent(&s, "y@one.example", "p-3", ONE, NOW + 2);
    sent(&s, "x@three.example", "p-4", ONE, NOW + 3);
    for (to, pid) in [
        ("z@one.example", "p-3"),
        ("z@two.example", "p-2"),
        ("z@four.example", "p-4"),
    ] {
        let send = ok(write(&s, JO, &[to], NOW + 60)).send_id;
        assert_eq!(theirs(&s, &send, ONE).as_deref(), Some(pid), "{to}");
    }
}

/// However often an id was used, only its last fifty pairs are looked at.
#[test]
fn an_id_used_over_and_over_costs_no_more() {
    let (_d, s, _) = ready();
    let send = ok(write(&s, JO, &["z@one.example"], NOW)).send_id;
    let txn = s.db.begin_write().unwrap();
    for i in 0..=50 {
        let host = if i == 0 { "one" } else { "two" };
        let to = [format!("x@{host}.example")].into();
        let id = mail_id(&s);
        Store::note_letter_id_in(&txn, &id, ONE, &format!("p-{i}"), &to, NOW + i).unwrap();
    }
    txn.commit().unwrap();
    let newest = "p-50".to_string();
    assert_eq!(theirs(&s, &send, ONE), Some(newest));
}

/// An id that can't be paired, or none, is no reason to refuse the report.
#[test]
fn a_report_counts_without_a_pair() {
    let (_d, s, _) = ready();
    let long = format!("{}@b", "a".repeat(MAX_LETTER_ID));
    let bad = ["", "a b@c", "a@b>\r\n<c", "a", &long];
    for (n, id) in bad.into_iter().map(Some).chain([None]).enumerate() {
        let send = ok(write(&s, JO, &[X], NOW + 60 * n as u64)).send_id;
        report(&s, &send, &[X], &format!("p-{n}"), id, NOW);
        assert_eq!(rows(&s), 0, "{id:?}");
    }
    let send = ok(write(&s, JO, &[X], NOW + 600)).send_id;
    report(&s, &send, &[X], "p:9", Some(ONE), NOW);
    assert_eq!(rows(&s), 0);
}

/// Two projects, the same ids: each has its own, and a project that takes the name of one that is
/// gone starts with none.
#[test]
fn pairs_are_a_projects_own() {
    let (_d, s, _) = ready();
    let send = sent(&s, X, "p-1", ONE, NOW);
    sender(&s, "b", "t2", "b.example");
    crate::store::test_support::mailbox(&s, "b", "t2", "eve@b.example", NOW);
    assert_eq!(written(&s, "b", "p-1"), None);
    assert_eq!(written(&s, "a", "p-1").as_deref(), Some(ONE));
    let nobodys = MailboxTarget {
        mbx_id: "mbx-0".into(),
        mailbox_id: "any".into(),
    };
    let ids = s.letter_ids_in(&nobodys, &["p-1".into()]).unwrap();
    assert!(ids.is_empty());

    let before = mail_id(&s);
    s.delete_mail_outbound("a").unwrap();
    assert_eq!(written(&s, "a", "p-1"), None);
    assert_eq!(theirs(&s, &send, ONE), None);
    s.request_mail_outbound("a", "t1", "again", NOW).unwrap();
    assert_ne!(mail_id(&s), before);
    assert_eq!(written(&s, "a", "p-1"), None);
    // What it left goes with the next sweep, long before its time.
    assert_eq!(rows(&s), 4);
    assert_eq!(s.gc_letter_ids(NOW).unwrap(), 1);
    assert_eq!((rows(&s), s.gc_letter_ids(NOW).unwrap()), (0, 0));
}

/// A row that another tenant's mailboxes lead to by its name is still not theirs.
#[test]
fn a_former_owners_pairs_arent_the_next_ones() {
    let (_d, s, _) = ready();
    sent(&s, X, "p-1", ONE, NOW);
    let txn = s.db.begin_write().unwrap();
    {
        let mut t = txn.open_table(MAIL_OUTBOUND).unwrap();
        let mut o: MailOutbound =
            serde_json::from_slice(t.get("a").unwrap().unwrap().value()).unwrap();
        o.tenant_id = "t9".into();
        t.insert("a", serde_json::to_vec(&o).unwrap().as_slice())
            .unwrap();
    }
    txn.commit().unwrap();
    assert_eq!(written(&s, "a", "p-1"), None);
}

#[test]
fn four_hundred_days_and_then_gone() {
    let (_d, s, _) = ready();
    sent(&s, X, "p-1", ONE, NOW);
    sent(&s, X, "p-2", ONE, NOW + DAY);
    let end = NOW + LETTER_IDS_SECS;
    assert_eq!(LETTER_IDS_SECS, 400 * DAY);
    assert_eq!(s.gc_letter_ids(end).unwrap(), 0);
    assert_eq!(s.gc_letter_ids(end + 1).unwrap(), 1);
    assert_eq!(written(&s, "a", "p-1"), None);
    assert_eq!(written(&s, "a", "p-2").as_deref(), Some(ONE));
    assert_eq!((rows(&s), count(&s)), (4, Some(1)));
    assert_eq!(s.gc_letter_ids(end + DAY + 1).unwrap(), 1);
    assert_eq!((rows(&s), count(&s)), (0, None));
}

/// Pairs written straight to the store, `n` of them.
fn many(s: &Store, mail_id: &str, n: usize, at: u64) {
    let txn = s.db.begin_write().unwrap();
    for i in 0..n {
        let (id, pid) = (format!("{i}@a.example"), format!("p-{i}"));
        let to = [X.to_string()].into();
        Store::note_letter_id_in(&txn, mail_id, &id, &pid, &to, at + i as u64).unwrap();
    }
    txn.commit().unwrap();
}

/// So many in one transaction, and one project's many don't hide the next one's.
#[test]
fn old_pairs_go_a_few_at_a_time() {
    let (_d, s, _) = ready();
    let n = LETTER_IDS_SWEPT + 10;
    many(&s, &mail_id(&s), n, NOW);
    // One of a project that is gone, sorted after the living one's.
    many(&s, "zz", 1, NOW);
    assert_eq!(s.gc_letter_ids(NOW).unwrap(), 1);
    assert_eq!(count(&s), Some(n as u64));
    let later = NOW + LETTER_IDS_SECS + n as u64;
    assert_eq!(s.gc_letter_ids(later).unwrap(), LETTER_IDS_SWEPT);
    assert_eq!(rows(&s), 3 * 10 + 1);
    assert_eq!(s.gc_letter_ids(later).unwrap(), 10);
    assert_eq!((rows(&s), s.gc_letter_ids(later).unwrap()), (0, 0));
}

/// An outbound row that can't be read may be the one a pair belongs to.
#[test]
fn an_unreadable_project_loses_only_what_is_old() {
    let (_d, s, _) = ready();
    sent(&s, X, "p-1", ONE, NOW);
    let txn = s.db.begin_write().unwrap();
    let mut t = txn.open_table(MAIL_OUTBOUND).unwrap();
    t.insert("a", &b"{"[..]).unwrap();
    drop(t);
    txn.commit().unwrap();
    assert_eq!(s.gc_letter_ids(NOW + DAY).unwrap(), 0);
    assert_eq!(s.gc_letter_ids(NOW + LETTER_IDS_SECS + 1).unwrap(), 1);
}

/// At the limit the oldest makes room; with a count that is wrong, it is put right.
#[test]
fn a_project_has_a_limit() {
    let (_d, s, _) = ready();
    let id = mail_id(&s);
    many(&s, &id, 3, NOW);
    set_count(&s, LETTER_IDS_KEPT);
    sent(&s, X, "p-new", ONE, NOW + 60);
    assert_eq!(written(&s, "a", "p-0"), None);
    assert!(written(&s, "a", "p-1").is_some() && written(&s, "a", "p-new").is_some());
    assert_eq!((rows(&s), count(&s)), (3 * 3 + 1, Some(LETTER_IDS_KEPT)));
    // Far too high: only what there is can go.
    set_count(&s, LETTER_IDS_KEPT + 100);
    sent(&s, X, "p-last", ONE, NOW + 120);
    assert_eq!((rows(&s), count(&s)), (4, Some(1)));
}

#[test]
fn no_more_than_fifty_are_looked_up() {
    let (_d, s, _) = ready();
    many(&s, &mail_id(&s), 60, NOW);
    let send = ok(write(&s, JO, &[X], NOW)).send_id;
    let ids = |f: fn(usize) -> String| (0..60).map(f).collect::<Vec<_>>();
    let out = s.letter_ids_out(&send, &ids(|i| format!("{i}@a.example")));
    assert_eq!(out.unwrap().len(), MAX_LETTER_IDS);
    let back = s.letter_ids_in(&target(&s, "a"), &ids(|i| format!("p-{i}")));
    assert_eq!(back.unwrap().len(), MAX_LETTER_IDS);
}

/// An older build opens the store, copies it: there is no table
/// that it doesn't know, and nothing of it among the rows of others.
#[test]
fn an_older_build_can_live_with_them() {
    let (d, s, _) = ready();
    sent(&s, X, "p-1", ONE, NOW);
    let txn = s.db.begin_read().unwrap();
    use redb::TableHandle;
    let tables = txn.list_tables().unwrap();
    assert!(tables.into_iter().all(|t| !t.name().contains("letter")));
    drop(txn);
    let at = d.path().join("copy");
    s.snapshot_to(&at).unwrap();
    let copy = Store::open(&at).unwrap();
    assert_eq!(written(&copy, "a", "p-1").as_deref(), Some(ONE));
    copy.gc_mail_ledger(NOW + 500 * DAY).unwrap();
    assert_eq!(rows(&copy), 4, "only their own sweep takes them");
}

/// The hourly round takes them all, however many transactions that needs.
#[tokio::test]
async fn the_hourly_round_removes_them() {
    let (_d, s, _) = ready();
    many(&s, &mail_id(&s), LETTER_IDS_SWEPT + 1, 0);
    let round = tokio::spawn(crate::mail::edge::ledger_gc_loop(s.clone()));
    let gone = async {
        while rows(&s) > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    let gone = tokio::time::timeout(std::time::Duration::from_secs(60), gone).await;
    round.abort();
    gone.expect("still there");
}

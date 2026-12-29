//! What is wrong with single things: each rule of the server's own list, and what the keeper says
//! of items ours and not.

use super::super::tests::{Bench, DAY, bench, copied, has, report, says, verdict};
use super::*;
use crate::offsite::files_send::tests::{PROJECT, TENANT};
use jkbase_backup::names;
use jkbase_backup::report::CopyName;
use jkbase_common::backup_status::BackupStatus;
use jkbase_control::store::test_support::{
    BadRow, edit_backup_item, plant_item_row, plant_project_row, queue_retire_note_raw,
};

impl Bench {
    /// `id`'s disk backups on, on a server that copies disks.
    fn with_disk(&mut self, id: &str) {
        self.watch.disks = true;
        self.disk_backups(id, true);
    }

    fn disk_backups(&self, id: &str, on: bool) {
        let generation = self.r.control.project_generation(id).unwrap().unwrap();
        let price = jkbase_common::disk_backup::PRICING.micro_usd_per_gb_month;
        (self.r.control)
            .set_disk_backup(id, &generation, on.then_some(price))
            .unwrap();
    }

    /// The next look, `days` after the first, all copied until then but what the test is about.
    async fn on_day(&mut self, days: u64) -> BackupStatus {
        let now = self.now + days * DAY;
        self.r.control.record_control_store_sent(now, "v1").unwrap();
        self.look(now).await
    }

    /// A look at report `seq` with these alerts.
    async fn told(&mut self, seq: u64, alerts: Vec<Alert>) -> BackupStatus {
        let mut r = report(seq, self.now);
        r.alerts = alerts;
        self.leave(&r);
        self.look(self.now).await
    }

    fn on_since(&self, unix: Option<u64>) {
        let mut state = self.r.control.keeper_state().unwrap();
        state.disks_on_since = unix;
        self.r.control.put_keeper_state(&state).unwrap();
    }

    fn known_of(&mut self, items: &[(ItemId, u64)]) {
        self.watch.set_aside = items.iter().copied().collect();
    }
}

fn never_copied_disk(s: &BackupStatus, project: &str) -> bool {
    s.problems.iter().any(|p| {
        p.what == ProblemKind::NeverCopied
            && p.kind == "disk"
            && p.project_id.as_deref() == Some(project)
    })
}

/// One alert of each kind about `subject`.
fn each(subject: Subject) -> [(ProblemKind, Alert); 4] {
    let copy = CopyName {
        record: "r/x".into(),
        version_id: "v1".into(),
    };
    [
        (
            ProblemKind::NoNewCopy,
            Alert::NoNewCopy {
                subject,
                last_unix: 77,
            },
        ),
        (
            ProblemKind::NoGoodCopy,
            Alert::NoGoodCopy {
                subject,
                last_good_unix: Some(66),
            },
        ),
        (ProblemKind::BadCopy, Alert::BadCopy { subject, copy }),
        (
            ProblemKind::CopiedAfterDelete,
            Alert::NoteIgnored { subject },
        ),
    ]
}

#[tokio::test]
async fn a_disk_opted_in_and_never_copied_is_said() {
    let mut b = bench().await;
    b.with_disk(PROJECT);
    b.r.add_project("out", TENANT);
    b.with_disk("out");
    b.disk_backups("out", false);
    assert!(!never_copied_disk(&b.on_day(0).await, PROJECT));
    let s = b.on_day(3).await;
    assert!(never_copied_disk(&s, PROJECT), "{:?}", s.problems);
    assert!(!never_copied_disk(&s, "out"));
}

/// With disk copies switched off on the server nobody's disk is late, by our list or the keeper's; a
/// copy found bad is still said, and so is all of it once they are on.
#[tokio::test]
async fn a_disk_is_not_late_while_disks_are_not_copied() {
    use ProblemKind::{BadCopy, CopiedAfterDelete, NeverCopied, NoGoodCopy, NoNewCopy};
    for on in [false, true] {
        let mut b = bench().await;
        b.watch.disks = on;
        let generation = b.r.control.project_generation(PROJECT).unwrap().unwrap();
        let price = jkbase_common::disk_backup::PRICING.micro_usd_per_gb_month;
        (b.r.control)
            .set_disk_backup(PROJECT, &generation, Some(price))
            .unwrap();
        let item = b.r.control.disk_backup_item(PROJECT, &generation);
        let item = item.unwrap().unwrap();
        let of_disk = |s: &BackupStatus| {
            let ours = s.problems.iter().filter(|p| p.kind == "disk");
            ours.map(|p| p.what).collect::<Vec<_>>()
        };
        // As if on for long.
        b.on_since(on.then_some(1));
        let late: &[ProblemKind] = if on { &[NeverCopied] } else { &[] };
        assert_eq!(of_disk(&b.on_day(3).await), late);
        let alerts = each(Subject::Item(item)).map(|(_, a)| a);
        let told = of_disk(&b.told(1, alerts.into()).await);
        let all = [NoNewCopy, NoGoodCopy, BadCopy, CopiedAfterDelete];
        assert_eq!(told, all[if on { 0 } else { 2 }..]);
    }
}

/// Switched on again after days off, a disk isn't late until a copy has had its time from then on.
#[tokio::test]
async fn a_disk_has_its_time_from_when_copies_were_switched_on() {
    use ProblemKind::{NeverCopied, NoGoodCopy, NoNewCopy};
    let mut b = bench().await;
    b.watch.disks = true;
    let generation = b.r.control.project_generation(PROJECT).unwrap().unwrap();
    let price = jkbase_common::disk_backup::PRICING.micro_usd_per_gb_month;
    (b.r.control)
        .set_disk_backup(PROJECT, &generation, Some(price))
        .unwrap();
    let mut late = Vec::new();
    for (day, on) in [
        (0, true),
        (3, true),
        (4, false),
        (20, true),
        (21, true),
        (22, true),
    ] {
        b.watch.disks = on;
        if never_copied_disk(&b.on_day(day).await, PROJECT) {
            late.push(day);
        }
    }
    assert_eq!(late, [3, 22]);
    // A good copy takes longer, as anywhere.
    let says = |days: u64, what| {
        let expect = Expect {
            aside: &SetAside::new(),
            disks_for: Some(days * DAY),
        };
        expect.says(ItemKind::Disk, what)
    };
    assert!(says(2, NeverCopied) && says(2, NoNewCopy) && !says(9, NoGoodCopy));
    assert!(says(10, NoGoodCopy));
}

/// Switched on while the clock was ahead: that date hides no late disk once the clock is right.
#[tokio::test]
async fn a_switch_on_still_to_come_counts_from_now() {
    let mut b = bench().await;
    b.with_disk(PROJECT);
    b.on_since(Some(b.now + 30 * DAY));
    assert!(!never_copied_disk(&b.on_day(0).await, PROJECT));
    let kept = b.r.control.keeper_state().unwrap().disks_on_since;
    assert_eq!(kept, Some(b.now));
    assert!(never_copied_disk(&b.on_day(3).await, PROJECT));
}

/// A project with its disk's backups on whose look can be made to fail: it has no object store, and
/// whether it has can't be told while its root is a link to itself.
const UNSURE: &str = "unsure";

fn unsure(b: &mut Bench) {
    b.r.add_project(UNSURE, TENANT);
    b.with_disk(UNSURE);
}

fn look_fails(b: &Bench, fail: bool) {
    let root = b.r.data_dir().join("objectstore").join(UNSURE);
    if fail {
        std::os::unix::fs::symlink(&root, &root).unwrap();
    } else {
        std::fs::remove_file(&root).unwrap();
    }
}

/// It is said of that project, and hides nothing of another.
#[tokio::test]
async fn a_project_that_cannot_be_read_is_said_at_once() {
    let mut b = bench().await;
    unsure(&mut b);
    b.r.add_project("other", TENANT);
    b.r.control.set_deployed_tier("other", "colocated").unwrap();
    b.on_day(0).await;
    look_fails(&b, true);
    let s = b.on_day(3).await;
    assert!(has(&s, ProblemKind::Unreadable, Some(UNSURE)));
    assert!(!has(&s, ProblemKind::Unreadable, Some("other")));
    assert!(has(&s, ProblemKind::NeverCopied, Some("other")));
    assert!(says(&s, "can't tell how its backups stand"));
    look_fails(&b, false);
    let s = b.on_day(3).await;
    assert!(!has(&s, ProblemKind::Unreadable, Some(UNSURE)));
}

/// A disk's item says it is to be copied: that needs no object stores up.
#[tokio::test]
async fn a_disk_is_watched_before_the_object_stores_are_up() {
    let mut b = bench().await;
    b.with_disk(PROJECT);
    let up = std::mem::take(&mut b.watch.files);
    assert!(!never_copied_disk(&b.on_day(1).await, PROJECT));
    assert!(never_copied_disk(&b.on_day(3).await, PROJECT));
    b.watch.files = up;
}

/// Since when a thing without an item has no copy outlasts a look at which its project couldn't be
/// read.
#[tokio::test]
async fn two_days_go_on_while_a_project_is_unread() {
    let mut b = bench().await;
    b.r.add_project(UNSURE, TENANT);
    b.r.control.set_deployed_tier(UNSURE, "colocated").unwrap();
    let never = |s: &BackupStatus| has(s, ProblemKind::NeverCopied, Some(UNSURE));
    b.on_day(0).await;
    look_fails(&b, true);
    b.on_day(1).await;
    look_fails(&b, false);
    assert!(never(&b.on_day(2).await));
}

/// What wasn't seen is forgotten only by a look that saw everything: with the object stores up and
/// every project read.
#[tokio::test]
async fn an_unseen_wait_is_forgotten_only_by_a_whole_look() {
    let b = bench().await;
    let control = &b.r.control;
    let expect = Expect {
        aside: &b.watch.set_aside,
        disks_for: None,
    };
    let mut state = KeeperState::default();
    state.uncopied.insert("unseen".into(), 5);
    look(control, None, &mut state, expect, b.now)
        .await
        .unwrap();
    assert_eq!(state.uncopied.get("unseen"), Some(&5));
    let svc = Some(&*b.r.svc);
    look(control, svc, &mut state, expect, b.now).await.unwrap();
    assert_eq!(state.uncopied.get("unseen"), None);
}

/// The two days don't start again when the item is made.
#[tokio::test]
async fn a_thing_has_one_key_before_and_after_its_item_is_made() {
    let b = bench().await;
    let control = &b.r.control;
    let project = control.get_project(PROJECT).unwrap().unwrap();
    let files = || async {
        let mut unread = Unread {
            project: PROJECT,
            found: Vec::new(),
        };
        let all = things(control, Some(&b.r.svc), &project, &mut unread).await;
        assert!(unread.found.is_empty());
        let t = all
            .0
            .into_iter()
            .find(|t| t.kind == ItemKind::Files)
            .unwrap();
        (t.item.is_some(), t.key)
    };
    let before = files().await;
    note_due(control, &b.r.svc).await.unwrap();
    let after = files().await;
    assert_eq!((before.0, after.0), (false, true));
    assert_eq!(before.1, after.1);
}

/// All is well by the catalogue, and the keeper sees otherwise: each kind is told as the
/// project's, or the control store's, until a report says no more of it.
#[tokio::test]
async fn what_the_keeper_alone_sees_wrong_is_said_of_its_project() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    let mut seq = 0;
    for (subject, project) in [
        (Subject::Item(item), Some(PROJECT)),
        (Subject::ControlStore, None),
    ] {
        for (what, alert) in each(subject) {
            seq += 2;
            let s = b.told(seq, vec![alert]).await;
            assert!(has(&s, what, project), "{what:?} {project:?}");
            assert_eq!((s.problems.len(), s.alerts.len()), (1, 1), "{what:?}");
            assert_eq!(says(&s, "the control store"), project.is_none());
            let s = b.told(seq + 1, vec![]).await;
            assert!(s.alerts.is_empty(), "{:?}", s.alerts);
        }
    }
}

/// A deleted project's copies are to end, so only that some still arrive is worth a word.
#[tokio::test]
async fn of_a_deleted_project_only_copies_still_arriving_are_said() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    b.r.control.tombstone_project(PROJECT).unwrap().unwrap();
    let alerts = each(Subject::Item(item)).map(|(_, a)| a);
    let s = b.told(1, alerts.into()).await;
    assert_eq!(s.problems.len(), 1, "{:?}", s.problems);
    assert!(has(&s, ProblemKind::CopiedAfterDelete, Some(PROJECT)));
}

/// What the catalogue doesn't know is called that, in one line however many, and never the
/// control store.
#[tokio::test]
async fn items_not_in_the_catalogue_are_told_as_that_in_one_line() {
    let mut b = bench().await;
    let ids = [ItemId::random(), ItemId::random(), ItemId::random()];
    let alerts = ids
        .iter()
        .flat_map(|id| each(Subject::Item(*id)).map(|(_, a)| a));
    let s = b.told(1, alerts.collect()).await;
    assert_eq!(s.alerts.len(), 1, "{:?}", s.alerts);
    assert!(says(&s, "3 things that aren't in the server's catalogue"));
    assert!(says(&s, "docs/keeper.md"));
    assert_eq!(s.problems.len(), 3);
    for id in ids {
        let p = s.problems.iter().find(|p| p.item == Some(id.to_hex()));
        let p = p.unwrap();
        assert_eq!(p.what, ProblemKind::NotInCatalogue);
        assert_eq!((&p.project_id, p.since_unix), (&None, Some(77)));
    }
}

/// The config sets one aside as of its newest copy: not another one, not after another copy, and
/// not while copies arrive. How many are is still shown.
#[tokio::test]
async fn an_item_set_aside_is_an_alert_again_if_a_copy_arrives() {
    let mut b = bench().await;
    let (known, other) = (ItemId::random(), ItemId::random());
    let stopped = |item, last_unix| {
        let subject = Subject::Item(item);
        let mut all = each(subject).map(|(_, a)| a).to_vec();
        all[0] = Alert::NoNewCopy { subject, last_unix };
        all
    };
    b.known_of(&[(known, 77)]);
    let s = b.told(1, stopped(known, 77)).await;
    assert!(s.alerts.is_empty() && s.problems.is_empty());
    assert_eq!(s.set_aside, 1);

    let s = b
        .told(2, [stopped(known, 77), stopped(other, 77)].concat())
        .await;
    assert!(says(&s, "about 1 things"), "{:?}", s.alerts);
    let s = b.told(3, stopped(known, 78)).await;
    assert!(says(&s, "about 1 things") && s.set_aside == 0);
    let s = b.told(4, stopped(known, 77).split_off(1)).await;
    assert!(says(&s, "about 1 things") && s.set_aside == 0);
}

/// Setting aside is for what we don't know: an item of ours stays an alert.
#[tokio::test]
async fn an_item_of_ours_cannot_be_set_aside() {
    let mut b = bench().await;
    let item = copied(&b.r.control, PROJECT, "r/a", 42);
    b.known_of(&[(item, 77)]);
    let alerts = each(Subject::Item(item)).map(|(_, a)| a);
    let s = b.told(1, alerts.into()).await;
    assert!(has(&s, ProblemKind::BadCopy, Some(PROJECT)));
    assert_eq!((s.problems.len(), s.set_aside), (4, 0));
}

/// One run finds the newest control store bad and an older one good, and stamps both alike: the
/// newest is bad, as the keeper says. A good one of a later run ends it.
#[tokio::test]
async fn a_bad_control_store_is_not_hidden_by_an_older_good_one_of_the_same_run() {
    let mut b = bench().await;
    let mut r = report(1, b.now);
    let older = verdict(names::CONTROL_STORE, true, b.now);
    let mut newest = verdict(names::CONTROL_STORE, false, b.now);
    newest.copy.version_id = "v2".into();
    r.alerts = vec![Alert::BadCopy {
        subject: Subject::ControlStore,
        copy: newest.copy.clone(),
    }];
    r.verdicts = vec![older, newest];
    b.leave(&r);
    let s = b.look(b.now).await;
    assert!(has(&s, ProblemKind::BadCopy, None));

    let mut r = report(2, b.now + DAY);
    r.verdicts = vec![verdict(names::CONTROL_STORE, true, b.now + DAY)];
    b.leave(&r);
    assert!(!has(&b.on_day(1).await, ProblemKind::BadCopy, None));
}

/// The other way round, as after a run cut short: the older one is checked first and is bad, then the
/// newest is good. The keeper has nothing to say, so nor have we; if it couldn't see all, we do.
#[tokio::test]
async fn an_older_bad_control_store_of_the_same_run_is_no_alert() {
    let mut b = bench().await;
    let mut both = report(1, b.now);
    let mut older = verdict(names::CONTROL_STORE, false, b.now);
    older.copy.version_id = "v0".into();
    both.verdicts = vec![older, verdict(names::CONTROL_STORE, true, b.now)];
    b.leave(&both);
    let s = b.look(b.now).await;
    assert!(s.problems.is_empty() && s.alerts.is_empty(), "{s:?}");

    both.seq = 2;
    both.alerts = vec![Alert::Keeper {
        message: "part of a listing couldn't be read".into(),
    }];
    b.leave(&both);
    assert!(has(&b.look(b.now).await, ProblemKind::BadCopy, None));
}

/// A good control-store copy counts only while whole reports call it good, and no longer once one says
/// it is to go. A bad one stays bad if a listing cut short leaves it out.
#[tokio::test]
async fn a_good_control_store_that_is_gone_counts_no_more() {
    let mut b = bench().await;
    let good = verdict(names::CONTROL_STORE, true, b.now);
    let mut r = report(1, b.now);
    r.verdicts = vec![good.clone()];
    b.leave(&r);
    b.look(b.now).await;
    let known = |b: &Bench| b.r.control.keeper_state().unwrap().control_good_unix;
    assert_eq!(known(&b), Some(b.now));
    let mut r = report(3, b.now);
    r.deleting.copies = vec![good.copy.clone()];
    r.verdicts = vec![good.clone()];
    b.leave(&r);
    b.look(b.now).await;
    assert_eq!(known(&b), None);
    let mut r = report(4, b.now);
    r.verdicts = vec![good];
    b.leave(&r);
    b.look(b.now).await;
    assert_eq!(known(&b), Some(b.now));
    let mut r = report(5, b.now);
    r.kept = Some(Default::default());
    b.leave(&r);
    b.look(b.now).await;
    assert_eq!(known(&b), None);
    let mut r = report(6, b.now);
    r.verdicts = vec![verdict(names::CONTROL_STORE, false, b.now)];
    b.leave(&r);
    b.look(b.now).await;
    b.leave(&report(7, b.now));
    assert!(has(&b.look(b.now).await, ProblemKind::BadCopy, None));
}

/// Another copy may first be good and fresh, of which the keeper says nothing: the alert is back once
/// that one is two days old.
#[tokio::test]
async fn a_good_new_copy_of_an_item_set_aside_is_an_alert_two_days_later() {
    let mut b = bench().await;
    let subject = Subject::Item(ItemId::random());
    let Subject::Item(id) = subject else {
        unreachable!()
    };
    let stopped = |last_unix| vec![Alert::NoNewCopy { subject, last_unix }];
    b.known_of(&[(id, 77)]);
    assert_eq!(b.told(1, stopped(77)).await.set_aside, 1);
    let s = b.told(2, vec![]).await;
    assert!(s.alerts.is_empty() && s.set_aside == 0);
    assert!(says(&b.told(3, stopped(99)).await, "about 1 things"));
}

/// The newest copy gone, or about to be: said at once, and until another is sent.
#[tokio::test]
async fn a_newest_copy_that_is_gone_is_said_until_the_next() {
    let mut b = bench().await;
    copied(&b.r.control, PROJECT, "r/a", 42);
    let mut r = report(1, b.now);
    r.gone_copies = vec![verdict("r/a", true, b.now).copy];
    b.leave(&r);
    let s = b.look(b.now).await;
    assert!(has(&s, ProblemKind::CopyGone, Some(PROJECT)), "{s:?}");
    assert!(says(&s, "the newest backup is gone from the provider"));
    let g = b.r.control.project_generation(PROJECT).unwrap().unwrap();
    let item =
        b.r.control
            .backup_item(PROJECT, &g, ItemKind::Files, super::FILES_ITEM)
            .unwrap();
    let sent = jkbase_control::store::SentObject {
        name: "r/b".into(),
        version_id: "v1".into(),
    };
    let nightly = CopySchedule::Nightly;
    b.r.control
        .record_files_copy(&item, sent, b.now + 1, 43, nightly, None)
        .unwrap();
    assert!(b.look(b.now + 1).await.alerts.is_empty());
}

/// Named as about to go, it is not said to be gone, nor that no new one came.
#[tokio::test]
async fn a_newest_copy_that_may_be_gone_is_not_called_gone() {
    let mut b = bench().await;
    copied(&b.r.control, PROJECT, "r/a", 42);
    let mut r = report(1, b.now);
    r.deleting.copies = vec![verdict("r/a", true, b.now).copy];
    b.leave(&r);
    let s = b.look(b.now).await;
    let kinds: Vec<_> = s.problems.iter().map(|p| p.what).collect();
    assert_eq!(kinds, [ProblemKind::CopyInDoubt]);
    assert!(says(&s, "may be gone from the provider"));
}

/// A mail disk no copy was ever made of is an alert after two days, whether or not the job ever looked
/// at it, and also while apps' disks aren't copied.
#[tokio::test]
async fn a_mail_disk_never_copied_is_said() {
    let mut b = bench().await;
    b.watch.disks = false;
    let store = b.r.control.clone();
    store.approve_mail(PROJECT, "", 1).unwrap();
    (store.enable_mailboxes(PROJECT, TENANT, 1 << 20, 1)).unwrap();
    let said = |s: &BackupStatus| {
        let mail = |p: &&Problem| p.kind == "mail" && p.what == ProblemKind::NeverCopied;
        s.problems.iter().filter(mail).count()
    };
    b.on_day(0).await;
    assert_eq!(said(&b.on_day(3).await), 0, "no VM, no disk");
    let seen = store.mailbox_plane(PROJECT).unwrap().unwrap();
    let seen = store.record_mail_vm(&seen).unwrap().plane;
    let on = store.step_mailbox_plane(&seen, jkbase_control::store::PlaneStep::On);
    on.unwrap().unwrap();
    assert_eq!(said(&b.on_day(3).await), 0, "it has two days");
    assert_eq!(said(&b.on_day(5).await), 1);
}

/// Mailboxes whose row can't be read are one alert, and take none of the project's others with them; nor is
/// what their item says lost.
#[tokio::test]
async fn unreadable_mailboxes_hide_no_other_alert() {
    let mut b = bench().await;
    b.with_disk(PROJECT);
    let store = b.r.control.clone();
    store.approve_mail(PROJECT, "", 1).unwrap();
    (store.enable_mailboxes(PROJECT, TENANT, 1 << 20, 1)).unwrap();
    let seen = store.mailbox_plane(PROJECT).unwrap().unwrap();
    let seen = store.record_mail_vm(&seen).unwrap().plane;
    let on = store.step_mailbox_plane(&seen, jkbase_control::store::PlaneStep::On);
    on.unwrap().unwrap();
    store
        .mail_disk_item(PROJECT, &seen.mbx_id)
        .unwrap()
        .unwrap();
    b.on_day(0).await;
    store.plant_plane_row(PROJECT, Some(b"{"));
    let s = b.on_day(5).await;
    assert!(never_copied_disk(&s, PROJECT), "{:?}", s.problems);
    let mail = |what| {
        let its = |p: &&Problem| p.kind == "mail" && p.what == what;
        s.problems.iter().filter(its).count()
    };
    assert_eq!(mail(ProblemKind::Unreadable), 1);
    assert_eq!(mail(ProblemKind::NeverCopied), 1);
    let unknown = s.problems.iter().filter(|p| p.kind == "unknown").count();
    assert_eq!(unknown, 0);
}

/// How many `Unreadable` there are of `project`, by what.
fn unreadable_of(s: &BackupStatus, project: &str) -> Vec<(String, Option<String>)> {
    let its = s
        .problems
        .iter()
        .filter(|p| p.what == ProblemKind::Unreadable && p.project_id.as_deref() == Some(project));
    its.map(|p| (p.kind.clone(), p.item.clone())).collect()
}

/// Each bad row is one alert, naming project and item, and hides none of that project's others, nor of
/// another's.
#[tokio::test]
async fn a_bad_row_is_said_once_and_hides_no_other() {
    for bad in BadRow::ALL {
        let mut b = bench().await;
        b.with_disk(PROJECT);
        b.r.add_project("other", TENANT);
        b.with_disk("other");
        let store = b.r.control.clone();
        store.set_deployed_tier(PROJECT, "colocated").unwrap();
        b.on_day(0).await;
        let generation = store.project_generation(PROJECT).unwrap().unwrap();
        let item = store.disk_backup_item(PROJECT, &generation);
        let item = item.unwrap().unwrap();
        let s = b.on_day(3).await;
        assert!(unreadable_of(&s, PROJECT).is_empty());
        let mend = bad.plant(&store, &item);
        // The bad upload is of the real now; the day before any look counts.
        let s = match bad {
            BadRow::Upload => b.look(super::super::super::worker::now_unix()).await,
            _ => b.on_day(3).await,
        };
        let one = [("disk".to_string(), Some(item.to_hex()))];
        assert_eq!(unreadable_of(&s, PROJECT), one, "{bad:?}");
        assert!(unreadable_of(&s, "other").is_empty());
        if bad != BadRow::Upload {
            assert!(never_copied_disk(&s, "other"), "{bad:?}");
            let db = |p: &Problem| p.kind == "database" && p.what == ProblemKind::NeverCopied;
            assert!(s.problems.iter().any(db), "{bad:?}: {:?}", s.problems);
        }
        mend();
        assert!(unreadable_of(&b.on_day(3).await, PROJECT).is_empty());
    }
}

/// One that says nothing of itself, a project's own row, and a deleted project's item.
#[tokio::test]
async fn what_says_nothing_of_itself_is_said_too() {
    let mut b = bench().await;
    b.with_disk(PROJECT);
    b.r.add_project("other", TENANT);
    b.r.add_project("gone", TENANT);
    b.with_disk("other");
    b.with_disk("gone");
    b.on_day(0).await;
    let store = b.r.control.clone();
    let item = |id: &str| {
        let generation = store.project_generation(id).unwrap().unwrap();
        store.disk_backup_item(id, &generation).unwrap().unwrap()
    };
    let (ours, gone) = (item(PROJECT), item("gone"));
    plant_item_row(&store, &ours, b"{");
    plant_item_row(&store, &gone, b"{");
    store.delete_project("gone").unwrap();
    queue_retire_note_raw(&store, &gone);
    let s = b.on_day(3).await;
    let one = [("unknown".to_string(), Some(ours.to_hex()))];
    assert_eq!(unreadable_of(&s, PROJECT), one);
    let of_gone = |p: &&Problem| p.item.as_ref() == Some(&gone.to_hex());
    let of_gone: Vec<_> = s.problems.iter().filter(of_gone).collect();
    assert_eq!(of_gone.len(), 1);
    assert_eq!(
        (of_gone[0].what, &of_gone[0].project_id),
        (ProblemKind::Unreadable, &None)
    );
    assert!(never_copied_disk(&s, "other"));

    plant_project_row(&store, "other", b"{");
    let s = b.on_day(3).await;
    assert_eq!(unreadable_of(&s, "other"), [("project".to_string(), None)]);
    assert_eq!(unreadable_of(&s, PROJECT), one);
}

/// What the keeper says of an item whose row can't be read is still said.
#[tokio::test]
async fn the_keepers_alert_of_a_bad_row_is_kept() {
    let mut b = bench().await;
    b.with_disk(PROJECT);
    let store = b.r.control.clone();
    let generation = store.project_generation(PROJECT).unwrap().unwrap();
    let item = store.disk_backup_item(PROJECT, &generation);
    let item = item.unwrap().unwrap();
    let _ = BadRow::Item.plant(&store, &item);
    let alerts = each(Subject::Item(item)).map(|(_, a)| a);
    let s = b.told(1, alerts.into()).await;
    for (what, _) in each(Subject::Item(item)) {
        assert!(s.problems.iter().any(|p| p.what == what), "{what:?}");
    }
}

/// Turned off, a disk's copies still cost its owner: that how much isn't known is said.
#[tokio::test]
async fn an_unknown_bill_is_said() {
    let mut b = bench().await;
    let store = b.r.control.clone();
    b.with_disk(PROJECT);
    let generation = store.project_generation(PROJECT).unwrap().unwrap();
    let item = store.disk_backup_item(PROJECT, &generation);
    let item = item.unwrap().unwrap();
    edit_backup_item(&store, &item, |i| i.created_unix -= 60);
    b.disk_backups(PROJECT, false);
    let _ = BadRow::Copy.plant(&store, &item);
    let one = [("disk".to_string(), None)];
    assert_eq!(unreadable_of(&b.on_day(0).await, PROJECT), one);
}

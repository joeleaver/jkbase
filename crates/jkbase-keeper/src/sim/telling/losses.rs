//! A copy that loses a file and gets it back, day by day, as the server's own code takes it: which
//! goes by dates, and never hears of what the keeper knows besides.

mod unfetched;

use super::*;
use crate::checker::Checker;
use jkbase_backup::report::Deletion;
use jkbase_control::store::{CopyVerdict, Project, ProjectState, SentObject, Store};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// The server's own catalogue, holding one copy of a project's files, and its rules for a report.
struct Server {
    store: Store,
    item: ItemId,
    copy: CopyName,
    _dir: tempfile::TempDir,
}

impl Server {
    fn of(c: &Sent) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        let project = Project {
            id: "p".into(),
            name: "p".into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
        };
        store.create_project(&project).unwrap();
        let generation = store.project_generation("p").unwrap().unwrap();
        let item = store
            .backup_item("p", &generation, ItemKind::Files, "files")
            .unwrap();
        let sent = SentObject {
            name: c.name.record.clone(),
            version_id: c.name.version_id.clone(),
        };
        let nightly = jkbase_control::store::CopySchedule::Nightly;
        store
            .record_files_copy(&item, sent, c.uploaded, 1, nightly, None)
            .unwrap();
        Self {
            store,
            item,
            copy: c.name.clone(),
            _dir: dir,
        }
    }

    /// As its watch does: which copies are there, then the verdicts.
    fn reads(&self, r: &KeeperReport) {
        self.store.record_copies_there(r).unwrap();
        let ours = r.verdicts.iter().filter(|v| v.copy == self.copy);
        let rows: Vec<_> = ours
            .map(|v| {
                let c = &v.copy;
                let found = CopyVerdict {
                    good: v.good,
                    checked_unix: v.checked_unix,
                    newest_may_be_missing: v.newest_may_be_missing,
                    whole_store: v.whole_store,
                };
                (&*c.record, &*c.version_id, found)
            })
            .collect();
        self.store.record_copy_verdicts(&rows).unwrap();
    }

    /// Whether it is good and when it was checked, if that is known.
    fn verdict(&self) -> Option<(bool, u64)> {
        let copy = self.store.list_backup_copies(&self.item).unwrap().remove(0);
        assert_eq!(copy.absent, None);
        copy.verdict.map(|v| (v.good, v.checked_unix))
    }

    fn good(&self) -> bool {
        self.verdict().is_some_and(|v| v.0)
    }

    fn bad(&self) -> bool {
        self.verdict().is_some_and(|v| !v.0)
    }
}

/// Opens copies like [`Reader`], but for those of `stuck` while it is `on`; and keeps what it saw.
#[derive(Default)]
struct Moody {
    reader: Reader,
    stuck: &'static [&'static str],
    on: AtomicBool,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl Checker for Moody {
    fn knows(&self, _: CopyKind) -> bool {
        true
    }

    async fn check(&self, c: CopyFiles<'_>, limit: Duration) -> Answer {
        let main = std::fs::read_to_string(c.main).unwrap();
        self.seen.lock().unwrap().push(main.clone());
        if self.on.load(Relaxed) && self.stuck.contains(&&*main) {
            return Answer::CouldNotTell("it hangs".into());
        }
        self.reader.check(c, limit).await
    }
}

impl Moody {
    fn took(&self) -> Vec<String> {
        std::mem::take(&mut self.seen.lock().unwrap())
    }
}

/// A project's copy, checked and good, and with `older` a second one a day later, good too.
struct Case {
    w: World,
    copy: Sent,
    key: String,
    server: Server,
}

impl Case {
    async fn new(older: bool) -> Self {
        let mut w = World::new().await;
        let item = ItemId::random();
        let mut sent = Vec::new();
        for n in 1..=1 + u64::from(older) {
            let part = w.file(&format!("part {n}"), FileRole::Part).await;
            let list = w.list(std::slice::from_ref(&part)).await;
            let c = w.files(item, n, list, std::slice::from_ref(&part)).await;
            sent.push((c, names::object(&part.id)));
            w.keep().await;
            w.tick(DAY);
        }
        let (copy, key) = sent.swap_remove(0);
        let server = Server::of(&copy);
        server.reads(&w.report());
        assert!(server.good());
        Self {
            w,
            copy,
            key,
            server,
        }
    }

    /// Today's run, by `checker`, and the server's reading of it. Then it is tomorrow.
    async fn day(&mut self, checker: Option<&dyn Checker>) -> Outcome {
        let o = run(&self.w.setup, checker, self.w.now).await.unwrap();
        self.server.reads(&o.report);
        assert!(self.w.provider.lock().deleted.is_empty());
        self.w.tick(DAY);
        o
    }

    fn told(&self, o: &Outcome) -> Option<(bool, u64)> {
        let v = o.report.verdicts.iter().find(|v| v.copy == self.copy.name);
        v.map(|v| (v.good, v.checked_unix))
    }
}

/// Good again the day the file is back, for the newest copy and for an older one, which no
/// weekly turn would reach; and again after a second loss.
#[tokio::test]
async fn a_copy_whole_again_is_good_again_the_same_day() {
    for older in [false, true] {
        let mut c = Case::new(older).await;
        let checker = Reader::default();
        for (gone, there) in [(1, 1), (3, 9), (9, 2)] {
            let lost = take(&c.w, &c.key);
            for day in 0..gone {
                let now = c.w.now;
                c.day(Some(&checker)).await;
                assert_eq!(c.server.verdict(), Some((false, now)), "{older}, day {day}");
            }
            give(&c.w, &lost);
            for day in 0..there {
                let back = c.w.now;
                let o = c.day(Some(&checker)).await;
                assert!(
                    c.server.good(),
                    "{older}, day {day}: {:?}",
                    c.server.verdict()
                );
                assert_eq!(o.report.deletion, Deletion::On);
                if day == 0 {
                    assert_eq!(c.told(&o), Some((true, back)));
                }
            }
        }
    }
}

/// Until the check has run it is bad, as of the loss: with no checker, on a day the bucket
/// can't be listed, by a wrong clock. A second loss before the check counts like the first.
#[tokio::test]
async fn a_copy_whole_again_is_not_good_before_its_check() {
    for older in [false, true] {
        let mut c = Case::new(older).await;
        let checker = Reader::default();
        let mut at = 0;
        for _ in 0..2 {
            let lost = take(&c.w, &c.key);
            at = c.w.now;
            c.day(None).await;
            give(&c.w, &lost);
            let o = c.day(None).await;
            assert_eq!(c.told(&o), Some((false, at)));
        }
        let ahead = c.w.now + 400 * DAY;
        let o = run(&c.w.setup, Some(&checker), ahead).await.unwrap();
        assert_eq!(c.told(&o), Some((false, at)));
        c.w.provider.lock().faults = Some(Box::new(|_, _, p, q| {
            let hit = p == "/nightly/" && q.contains("versions") && !q.contains("prefix=r");
            hit.then_some(Fault::Refuse)
        }));
        let o = c.day(Some(&checker)).await;
        assert!(matches!(o.report.deletion, Deletion::Blocked(_)));
        // A listing without the copy says nothing of it, and what was said stands.
        assert_eq!(c.told(&o), None);
        assert_eq!(c.server.verdict(), Some((false, at)));
        c.w.provider.lock().faults = None;
        c.day(Some(&checker)).await;
        assert!(c.server.good());
    }
}

/// Its check can't tell, for days: it stays bad, is tried once a run, and doesn't keep the
/// item's new copies from theirs. Nor do they keep it from its own.
#[tokio::test]
async fn a_check_that_cannot_tell_leaves_it_bad() {
    let mut c = Case::new(true).await;
    let Subject::Item(item) = c.copy.item else {
        unreachable!()
    };
    let checker = Moody {
        stuck: &["good 1"],
        ..Moody::default()
    };
    let lost = take(&c.w, &c.key);
    let at = c.w.now;
    c.day(Some(&checker)).await;
    give(&c.w, &lost);
    checker.on.store(true, Relaxed);
    checker.took();
    for n in 3..12 {
        let part = c.w.file("part", FileRole::Part).await;
        let list = c.w.list(std::slice::from_ref(&part)).await;
        c.w.files(item, n, list, &[part]).await;
        let o = c.day(Some(&checker)).await;
        assert_eq!(c.told(&o), Some((false, at)));
        let took = checker.took();
        let tries = took.iter().filter(|t| *t == "good 1").count();
        assert_eq!(tries, 1, "day {n}: {took:?}");
        assert!(took.contains(&format!("good {n}")), "day {n}: {took:?}");
    }
    checker.on.store(false, Relaxed);
    c.day(Some(&checker)).await;
    assert!(c.server.good());
}

/// The loss is seen by a clock that is wrong, and the file is back before the next run: it is
/// good only by a check made since, and then it is. Also if only the report of that run was kept.
#[tokio::test]
async fn a_loss_on_a_day_with_a_wrong_clock_counts() {
    for older in [false, true] {
        for (wrong, saved) in [(400 * DAY, true), (3600, true), (3600, false)] {
            let mut c = Case::new(older).await;
            let notes = c.w.setup.state_dir.join("notes");
            let before = std::fs::read(&notes).unwrap();
            let lost = take(&c.w, &c.key);
            let o = run(&c.w.setup, None, c.w.now + wrong).await.unwrap();
            let clock = |p: &String| p.contains("the clock says");
            assert!(o.problems.iter().any(clock), "{:?}", o.problems);
            if !saved {
                std::fs::write(&notes, before).unwrap();
            }
            give(&c.w, &lost);
            let o = c.day(None).await;
            assert!(!c.told(&o).unwrap().0 && c.server.bad());
            c.day(Some(&Reader::default())).await;
            assert!(c.server.good());
        }
    }
}

/// Eight databases lose a file and get it back again and again, half of them each day, with
/// bytes for four checks a day: one that is well has its first check and its weekly ones.
#[tokio::test]
async fn losses_that_keep_coming_keep_nobody_from_a_check() {
    let mut w = World::new().await;
    let mut all = Vec::new();
    for n in 0..8 {
        let c = w.database(ItemId::random(), &format!("good {n}")).await;
        all.push(c.files[0].0.clone());
    }
    w.keep().await;
    w.tick(DAY);
    w.database(ItemId::random(), "good and well").await;
    let size = |key: &String| {
        let s = w.provider.lock();
        let o = s.objects.iter().find(|o| o.key == *key);
        o.unwrap().body.len() as u64
    };
    w.setup.check_bytes = 4 * all.iter().map(size).max().unwrap();
    let checker = Moody::default();
    let mut out: Vec<Option<Object>> = vec![None; all.len()];
    let (mut well, mut others) = (Vec::new(), 0);
    for day in 0..36 {
        for (i, key) in all.iter().enumerate() {
            match out[i].take() {
                Some(o) => give(&w, &o),
                None if i % 2 == day % 2 => out[i] = Some(take(&w, key)),
                None => {}
            }
        }
        run(&w.setup, Some(&checker), w.now).await.unwrap();
        for t in checker.took() {
            match t == "good and well" {
                true => well.push(day),
                false => others += 1,
            }
        }
        w.tick(DAY);
    }
    assert!(others > 60, "only {others} checks of the others");
    assert!(well[0] <= 2, "{well:?}");
    assert!(well.windows(2).all(|d| d[1] - d[0] <= 10), "{well:?}");
    assert!(well.len() >= 4, "{well:?}");
}

/// Ten copies of one item lost the same part, and there is time for one check a day: another item
/// waits for none of them.
#[tokio::test]
async fn many_copies_whole_again_have_one_turn() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    for n in 0..10 {
        let parts = std::slice::from_ref(&part);
        w.files(item, n, list.clone(), parts).await;
        w.keep().await;
        w.tick(DAY);
    }
    let lost = take(&w, &names::object(&part.id));
    w.go().await.unwrap();
    give_read(&w, &lost);
    w.tick(DAY);
    w.setup.check_secs = 0;
    w.database(ItemId::random(), "good other").await;
    let checker = Moody::default();
    let mut left = 10;
    // The other, new, joined at the back. It and the item's newest have weekly checks besides.
    for day in 0..13 {
        let o = run(&w.setup, Some(&checker), w.now).await.unwrap();
        let took = checker.took();
        assert_eq!(took.len(), 1, "day {day}: {took:?}");
        let other = took[0] == "good other";
        assert_eq!(other, day % 7 == 1, "day {day}: {took:?}");
        let bad = o.report.verdicts.iter().filter(|v| !v.good).count();
        assert!(day != 7 || took[0] == "good 9", "{took:?}");
        left -= usize::from(!other && day != 7);
        assert_eq!(bad, left, "day {day}");
        w.tick(DAY);
    }
    assert_eq!(left, 0);
}

/// Neither an item's new copy whose check never ends nor its older ones that are whole again,
/// and whose checks don't end either, keep each other from being tried.
#[tokio::test]
async fn checks_that_never_end_share_the_items_turns() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    let own = w.file("another part", FileRole::Part).await;
    let new = w.list(std::slice::from_ref(&own)).await;
    for n in 0..9 {
        let parts = std::slice::from_ref(&part);
        w.files(item, n, list.clone(), parts).await;
        w.keep().await;
        w.tick(DAY);
    }
    let lost = take(&w, &names::object(&part.id));
    w.go().await.unwrap();
    give(&w, &lost);
    w.tick(DAY);
    w.files(item, 9, new, &[own]).await;
    let checker = Moody {
        stuck: &[
            "good 0", "good 1", "good 2", "good 3", "good 4", "good 5", "good 6", "good 7",
            "good 8", "good 9",
        ],
        on: true.into(),
        ..Moody::default()
    };
    let mut older = Vec::new();
    for day in 1..=28 {
        run(&w.setup, Some(&checker), w.now).await.unwrap();
        let took = checker.took();
        // The new one is tried daily, on those days second.
        let new = took.last().is_some_and(|t| t == "good 9");
        assert!(new && took.len() <= 2, "day {day}: {took:?}");
        if took.len() == 2 {
            older.push((day, took[0].clone()));
        }
        w.tick(DAY);
    }
    // One a week, each time another.
    let days: Vec<u64> = older.iter().map(|o| o.0).collect();
    assert_eq!(days, [7, 14, 21, 28], "{older:?}");
    let which: BTreeSet<&String> = older.iter().map(|o| &o.1).collect();
    assert_eq!(which.len(), 4, "{older:?}");
}

/// Two copies lost the same file. It is back, but the newer copy's check never ends and no copy
/// follows: the older one is tried within the week all the same, and good again.
#[tokio::test]
async fn a_newer_copy_tried_daily_does_not_put_off_the_older_ones_check() {
    for newer_was_checked in [false, true] {
        let mut w = World::new().await;
        let item = ItemId::random();
        let part = w.file("part", FileRole::Part).await;
        let list = w.list(std::slice::from_ref(&part)).await;
        for n in 0..2 {
            let parts = std::slice::from_ref(&part);
            w.files(item, n, list.clone(), parts).await;
            if n == 0 || newer_was_checked {
                w.keep().await;
            }
            w.tick(DAY);
        }
        let lost = take(&w, &names::object(&part.id));
        w.go().await.unwrap();
        give(&w, &lost);
        w.tick(DAY);
        let checker = Moody {
            stuck: &["good 1"],
            on: true.into(),
            ..Moody::default()
        };
        let mut older = None;
        for day in 1..=20 {
            let o = run(&w.setup, Some(&checker), w.now).await.unwrap();
            if checker.took().iter().any(|t| t == "good 0") {
                older = older.or(Some(day));
                assert!(o.report.verdicts.iter().any(|v| v.good));
            }
            w.tick(DAY);
        }
        assert!(
            older.is_some_and(|d| d <= 8),
            "{newer_was_checked} {older:?}"
        );
    }
}

/// Every day the item's new copy takes all the time there is: within the week the older one, whole
/// again, has the day.
#[tokio::test]
async fn new_copies_leave_an_older_one_its_turn() {
    let mut c = Case::new(true).await;
    let Subject::Item(item) = c.copy.item else {
        unreachable!()
    };
    let part = c.w.file("part", FileRole::Part).await;
    let list = c.w.list(std::slice::from_ref(&part)).await;
    let mut n = 3;
    let lost = take(&c.w, &c.key);
    c.w.files(item, n, list.clone(), std::slice::from_ref(&part))
        .await;
    c.day(Some(&Reader::default())).await;
    give_read(&c.w, &lost);
    c.w.setup.check_secs = 0;
    let checker = Moody::default();
    let mut days = 0;
    while !c.server.good() {
        days += 1;
        assert!(days <= 7, "still bad");
        n += 1;
        c.w.files(item, n, list.clone(), std::slice::from_ref(&part))
            .await;
        c.day(Some(&checker)).await;
        assert_eq!(checker.took().len(), 1);
    }
    assert!(days > 1);
}

/// The newer copy is told bad and its check can't tell: the older, the only one told good, stays
/// until it can.
#[tokio::test]
async fn the_only_copy_told_good_is_kept() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let old = w.database(db, "good old").await;
    w.keep().await;
    w.tick(DAY);
    let new = w.database(db, "good new").await;
    for _ in 0..29 {
        w.keep().await;
        w.tick(DAY);
    }
    assert!(w.there(&old));
    let checker = Moody {
        stuck: &["good new"],
        ..Moody::default()
    };
    let lost = take(&w, &new.files[0].0);
    run(&w.setup, Some(&checker), w.now).await.unwrap();
    give(&w, &lost);
    checker.on.store(true, Relaxed);
    for day in 0..40 {
        w.tick(DAY);
        let o = run(&w.setup, Some(&checker), w.now).await.unwrap();
        assert_eq!(o.report.deletion, Deletion::On);
        let told = |c: &Sent| o.report.verdicts.iter().any(|v| v.copy == c.name && v.good);
        assert!(told(&old) && !told(&new) && w.whole(&old), "day {day}");
    }
    checker.on.store(false, Relaxed);
    for _ in 0..32 {
        w.tick(DAY);
        w.keep().await;
    }
    assert!(!w.there(&old) && w.whole(&new));
}

/// The notes are lost, or damaged, while the server holds the copy for bad: the last report
/// still says so, and it is checked again.
#[tokio::test]
async fn a_loss_outlives_the_notes() {
    for damaged in [false, true] {
        for back_first in [false, true] {
            let mut c = Case::new(true).await;
            let checker = Reader::default();
            let lost = take(&c.w, &c.key);
            c.day(Some(&checker)).await;
            if back_first {
                give(&c.w, &lost);
            }
            let notes = c.w.setup.state_dir.join("notes");
            match damaged {
                true => std::fs::write(&notes, "torn").unwrap(),
                false => std::fs::remove_file(&notes).unwrap(),
            }
            let o = c.day(None).await;
            assert!(!c.told(&o).unwrap().0);
            if !back_first {
                give(&c.w, &lost);
            }
            c.day(Some(&checker)).await;
            assert!(c.server.good(), "{damaged} {back_first}");
        }
    }
}

/// The run that sees the loss is killed, or its disk fails, at any step: whatever report it
/// left, the copy is good for the server once it is whole and a run has ended well.
#[tokio::test]
async fn a_loss_told_by_a_run_cut_off_is_made_good() {
    let mut c = Case::new(true).await;
    // Something goes with it: a report then comes before the notes are saved.
    let retired = ItemId::random();
    c.w.database(retired, "good, and large enough").await;
    c.w.keep().await;
    c.w.tick(DAY);
    c.w.note(retired).await;
    let lost = take(&c.w, &c.key);
    let (saved, before) = (Saved::of(&c.w), c.w.report());
    let mut told = 0;
    let harms = [Harm::Kill, Harm::Once, Harm::DiskFull];
    // Without a checker no check saves the notes on the way.
    for (harm, unchecked) in harms.into_iter().flat_map(|h| [(h, false), (h, true)]) {
        for at in 1.. {
            saved.restore(&mut c.w);
            c.server = Server::of(&c.copy);
            c.server.reads(&before);
            assert!(c.server.good());
            c.w.unchecked = unchecked;
            let (_, hit, _) = harmed(&c.w, harm, at).await;
            c.w.unchecked = false;
            for r in reports(&c.w) {
                c.server.reads(&r);
            }
            told += usize::from(c.server.bad());
            give(&c.w, &lost);
            c.w.tick(DAY);
            c.w.keep().await;
            c.server.reads(&c.w.report());
            assert!(c.server.good(), "{harm:?} {unchecked} at {at}: {hit:?}");
            if hit.is_none() {
                break;
            }
        }
    }
    assert!(told > 3, "the loss was told only {told} times");
}

/// Two of them, each larger than a turn's share of the day's bytes: the second, cut short, goes
/// on in what is left of the same day.
#[tokio::test]
async fn one_cut_short_goes_on_the_same_day() {
    let mut w = World::new().await;
    let mut all = Vec::new();
    for n in 0..2 {
        all.push(w.database(ItemId::random(), &format!("good {n}")).await);
    }
    w.keep().await;
    w.tick(DAY);
    let lost: Vec<_> = all.iter().map(|c| take(&w, &c.files[0].0)).collect();
    w.go().await.unwrap();
    lost.iter().for_each(|o| give(&w, o));
    w.setup.check_bytes = 3 * lost.iter().map(|o| o.body.len() as u64).max().unwrap();
    w.tick(DAY);
    let o = w.keep().await;
    let good = o.report.verdicts.iter().filter(|v| v.good).count();
    assert_eq!(good, 2, "{:?}", o.report.verdicts);
}

/// Found bad for a missing file by its very first check, it is no less due when that is back,
/// also behind a newer good copy.
#[tokio::test]
async fn a_copy_never_good_is_checked_once_whole() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let c = w.database(db, "good 1").await;
    let server = Server::of(&c);
    let lost = take(&w, &c.files[0].0);
    let o = w.go().await.unwrap();
    server.reads(&o.report);
    assert!(server.bad());
    w.tick(DAY);
    w.database(db, "good 2").await;
    w.go().await.unwrap();
    give(&w, &lost);
    w.tick(DAY);
    server.reads(&w.keep().await.report);
    assert!(server.good());
}

/// It is due from the first run after the loss; and a check by a clock put back a little, so dated
/// before the loss, doesn't end it: the server would ignore it.
#[tokio::test]
async fn a_loss_ends_only_by_a_later_check() {
    use crate::{losses, notes::Checked, rules, scan};
    let c = Case::new(true).await;
    let (inv, t) = (scan::scan(&c.w.setup, c.w.dir.path()).await, c.w.now);
    let (mut n, _) = crate::notes::Store::new(&c.w.setup.state_dir)
        .load(false)
        .unwrap();
    let name = &c.copy.name;
    let due = |n: &crate::notes::Notes, now| {
        let items = rules::items(&inv, &n.verdicts());
        let next = losses::next(&inv, &items[&c.copy.item], n, now);
        next.is_some_and(|i| inv.copies[i as usize].name == *name)
    };
    assert!(!due(&n, t));
    losses::seen(&mut n, name, t, "gone");
    assert!(!due(&n, t) && due(&n, t + 1));
    // Where the newer copy is due too, that goes first until this one has waited a week; and one
    // whose try that very run cut short goes on. One that came to nothing waits another week.
    let week = t + 7 * DAY;
    assert!(!due(&n, week - DAY) && due(&n, week));
    let before = n.begin(c.copy.item, name, true, week);
    let kept = n.clone();
    n.undo(c.copy.item, name, before, true);
    assert!(due(&n, week) && due(&n, week + 1));
    n = kept;
    assert!(!due(&n, week) && !due(&n, week + 1) && due(&n, week + 7 * DAY));
    let mut check = |unix| {
        let why = None;
        n.record(
            c.copy.item,
            name,
            Checked {
                good: true,
                unix,
                why,
                newest_may_be_missing: false,
                whole_store: false,
            },
        );
        let told = losses::as_listed(&n, &inv).copies[name]
            .checked
            .clone()
            .unwrap();
        (told.good, told.unix, due(&n, t + DAY))
    };
    assert_eq!(check(t), (false, t, true));
    assert_eq!(check(t + 3), (true, t + 3, false));
}

//! A copy that loses a file and gets it back, day by day, as the server's own code takes it: which
//! goes by dates, and never hears of what the keeper knows besides.

use super::*;
use crate::checker::Checker;
use jkbase_backup::report::Deletion;
use jkbase_control::store::{Project, ProjectState, SentObject, Store};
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
            offsite_backup: false,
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
                (&*c.record, &*c.version_id, v.good, v.checked_unix)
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
    stuck: &'static str,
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
        if self.on.load(Relaxed) && main == self.stuck {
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

fn take(w: &World, key: &str) -> Object {
    let mut s = w.provider.lock();
    let at = s.objects.iter().position(|o| o.key == key).unwrap();
    s.objects.remove(at)
}

fn give(w: &World, o: &Object) {
    w.provider.lock().objects.push(o.clone());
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
        stuck: "good 1",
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
        // The first try goes first; from then on the new copy does, and none is left out.
        let new = format!("good {n}");
        assert_eq!(took.contains(&new), n > 3, "day {n}: {took:?}");
    }
    checker.on.store(false, Relaxed);
    c.day(Some(&checker)).await;
    assert!(c.server.good());
}

/// Its first try is ahead of an item that has waited longer; the next one, had the first come to
/// nothing, isn't. There is time for one check a day.
#[tokio::test]
async fn a_copy_whole_again_goes_first_once() {
    let mut c = Case::new(false).await;
    let checker = Moody {
        stuck: "good 1",
        ..Moody::default()
    };
    let lost = take(&c.w, &c.key);
    c.day(Some(&checker)).await;
    give(&c.w, &lost);
    c.w.setup.check_secs = 0;
    checker.on.store(true, Relaxed);
    checker.took();
    for n in 0..2 {
        c.w.database(ItemId::random(), &format!("good db {n}"))
            .await;
    }
    c.day(Some(&checker)).await;
    assert_eq!(checker.took(), ["good 1"]);
    for _ in 0..2 {
        c.day(Some(&checker)).await;
        let took = checker.took();
        assert!(
            took.len() == 1 && took[0].starts_with("good db"),
            "{took:?}"
        );
    }
    checker.on.store(false, Relaxed);
    c.day(Some(&checker)).await;
    assert!(c.server.good());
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

/// No copy has two tries in a run, whatever came of the first; and a check by a clock put back
/// a little, so dated before the loss, doesn't end it: the server would ignore it.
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
        next.is_some_and(|(i, _)| inv.copies[i as usize].name == *name)
    };
    assert!(!due(&n, t));
    losses::seen(&mut n, name, t, "gone");
    assert!(!due(&n, t) && due(&n, t + 1));
    losses::trying(&mut n, name, t + 1, false);
    assert!(!due(&n, t + 1) && due(&n, t + 2));
    losses::trying(&mut n, name, t + 2, true);
    assert!(due(&n, t + 2));
    let mut check = |unix| {
        let why = None;
        n.record(
            c.copy.item,
            name,
            Checked {
                good: true,
                unix,
                why,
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

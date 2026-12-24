//! The rule that nothing goes untold, against a failure at every step of a run in turn: each
//! request to the provider and each thing done on this machine ([`crate::steps`]).

mod bounds;
mod losses;

use super::*;
use crate::fake_s3::{Fault, Object};
use crate::view::label;
use axum::http::Method;
use futures_util::FutureExt;
use jkbase_backup::report::Alert;
use std::panic::AssertUnwindSafe;
use std::path::Path;

/// What happens at the chosen step.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Harm {
    /// It fails.
    Once,
    /// A request is carried out, and the answer is an error.
    Lost,
    /// Nothing can be written on this machine any more.
    DiskFull,
    /// Nothing on this machine works any more.
    DiskDead,
    /// The provider refuses everything from here on.
    Refused,
    /// The run is killed before it.
    Kill,
    /// A request is carried out, and the run is killed before the answer.
    KillAfter,
}

struct Script {
    harm: Harm,
    /// The step it happens at; the first is 1.
    at: usize,
    n: usize,
    /// The first step harmed.
    hit: Option<String>,
}

impl Script {
    /// Whether to harm this step, `goes_on` being whether the harm lasts.
    fn next(&mut self, goes_on: bool, what: impl FnOnce() -> String) -> bool {
        self.n += 1;
        let hit = self.n == self.at || (goes_on && self.n > self.at);
        if hit && self.hit.is_none() {
            self.hit = Some(what());
        }
        hit
    }

    fn here(&mut self, what: &str) -> std::io::Result<()> {
        let reads = what.starts_with("read") || what.starts_with("list");
        let goes_on = match self.harm {
            Harm::DiskFull => !reads && !what.starts_with("remove"),
            Harm::DiskDead => true,
            _ => false,
        };
        let spared = match self.harm {
            Harm::DiskFull => !goes_on,
            Harm::Lost | Harm::Refused | Harm::KillAfter => true,
            _ => false,
        };
        if spared {
            self.n += 1;
            return Ok(());
        }
        if !self.next(goes_on, || what.to_string()) {
            return Ok(());
        }
        if self.harm == Harm::Kill {
            // As a panic, but a silent one.
            std::panic::resume_unwind(Box::new("killed"));
        }
        Err(std::io::Error::other(format!("no luck: {what}")))
    }

    fn there(&mut self, m: &Method, path: &str, q: &str) -> Option<Fault> {
        let (goes_on, fault) = match self.harm {
            Harm::Once => (false, Fault::Refuse),
            Harm::Lost => (false, Fault::Lose),
            Harm::Refused => (true, Fault::Refuse),
            // Nothing sent after the end of the run arrives.
            Harm::Kill => (true, Fault::Hang),
            Harm::KillAfter if self.n + 1 > self.at => (true, Fault::Hang),
            Harm::KillAfter => (true, Fault::LoseAndHang),
            Harm::DiskFull | Harm::DiskDead => {
                self.n += 1;
                return None;
            }
        };
        let hit = self.next(goes_on, || format!("{m} {path}?{q}"));
        hit.then_some(fault)
    }
}

fn take(w: &World, key: &str) -> Object {
    let log = std::fs::read(w.setup.state_dir.join("parts")).unwrap_or_default();
    std::fs::write(w.dir.path().join("read before"), log).unwrap();
    let mut s = w.provider.lock();
    let at = s.objects.iter().position(|o| o.key == key).unwrap();
    s.objects.remove(at)
}

fn give(w: &World, o: &Object) {
    w.provider.lock().objects.push(o.clone());
}

/// And as if what was taken had been read again since: for days with time for one check, where
/// reading the part would have a turn of its own.
fn give_read(w: &World, o: &Object) {
    give(w, o);
    let mut log = std::fs::read(w.setup.state_dir.join("parts")).unwrap();
    log.extend(std::fs::read(w.dir.path().join("read before")).unwrap());
    std::fs::write(w.setup.state_dir.join("parts"), log).unwrap();
}

/// A world as it was, to begin again from.
struct Saved {
    objects: Vec<Object>,
    now: u64,
    deleted: Vec<(String, String)>,
    state: tempfile::TempDir,
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let to = to.join(e.file_name());
        match e.file_type().unwrap().is_dir() {
            true => copy_dir(&e.path(), &to),
            false => drop(std::fs::copy(e.path(), to).unwrap()),
        }
    }
}

impl Saved {
    fn of(w: &World) -> Self {
        let state = tempfile::tempdir().unwrap();
        copy_dir(&w.setup.state_dir, state.path());
        let s = w.provider.lock();
        Self {
            objects: s.objects.clone(),
            now: s.now,
            deleted: s.deleted.clone(),
            state,
        }
    }

    fn restore(&self, w: &mut World) {
        std::fs::remove_dir_all(&w.setup.state_dir).unwrap();
        copy_dir(self.state.path(), &w.setup.state_dir);
        let mut s = w.provider.lock();
        s.objects = self.objects.clone();
        s.deleted = self.deleted.clone();
        s.now = self.now;
        (w.now, w.began) = (self.now, self.now);
    }
}

enum End {
    Done(Box<Outcome>),
    Failed,
    Killed,
}

/// One run with `harm` at step `at`: how it ended, the step harmed, if it can come to this
/// harm, and how many steps there were.
async fn harmed(w: &World, harm: Harm, at: usize) -> (End, Option<String>, usize) {
    let script = Arc::new(Mutex::new(Script {
        harm,
        at,
        n: 0,
        hit: None,
    }));
    let _ = w.provider.hung.notified().now_or_never();
    let (here, there) = (script.clone(), script.clone());
    let hook = move |what: &'static str| {
        // A kill is a panic, which poisons it.
        let mut s = here.lock().unwrap_or_else(|e| e.into_inner());
        s.here(what)
    };
    crate::steps::HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    w.provider.lock().faults = Some(Box::new(move |_, m, p, q| {
        let mut s = there.lock().unwrap_or_else(|e| e.into_inner());
        s.there(m, p, q)
    }));
    let end = tokio::select! {
        r = AssertUnwindSafe(w.go()).catch_unwind() => match r {
            Ok(Ok(o)) => End::Done(Box::new(o)),
            Ok(Err(_)) => End::Failed,
            Err(_) => End::Killed,
        },
        () = w.provider.hung.notified() => End::Killed,
    };
    crate::steps::HOOK.with(|h| *h.borrow_mut() = None);
    if matches!(end, End::Killed) {
        // What was on its way gets there, and is never answered.
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    w.provider.lock().faults = None;
    let mut s = script.lock().unwrap_or_else(|e| e.into_inner());
    (end, s.hit.take(), s.n)
}

/// A world on a day when something of every kind goes, and a large deletion is found.
async fn full() -> World {
    let mut w = World::new().await;
    w.provider.lock().page = 1000;
    let (db, item) = (ItemId::random(), ItemId::random());
    let (noted, retired) = (ItemId::random(), ItemId::random());
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    w.files(item, 1, list, std::slice::from_ref(&part)).await;
    w.database(db, "good").await;
    w.database(retired, "good, and large enough").await;
    // A note that the next copy overrules.
    w.note(noted).await;
    w.tick(60);
    w.database(noted, "good").await;
    // An hourly copy.
    let src = w.dir.path().join("src");
    std::fs::write(&src, "good").unwrap();
    let main = { &w.hourly }.send_file(&w.key, &src, Encoding::Zstd, FileRole::Main);
    let main = main.await.unwrap();
    let r = CopyRecord::new_files(item, 9, CopySchedule::Hourly, w.now, vec![main]);
    w.hourly.send_record(&r).await.unwrap();
    // Two versions of one file that no copy names; a record given up.
    let id = names::object(&jkbase_seal::ObjectId::random());
    for body in ["one", "two"] {
        w.provider.lock().put("nightly", &id, body.into(), false);
    }
    let version = w
        .provider
        .lock()
        .put("nightly", "r/no", "junk".into(), false);
    w.setup.discard.insert(crate::view::at("r/no", &version));
    w.keep().await;
    w.tick(DAY);
    let new_part = w.file("new part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&new_part)).await;
    w.files(item, 2, list, std::slice::from_ref(&new_part))
        .await;
    w.setup.deletion = false;
    w.quiet(32).await;
    w.setup.deletion = true;
    // Only the last report matters, and each is verified every time.
    for r in std::fs::read_dir(&w.setup.report_dir).unwrap() {
        let path = r.unwrap().path();
        if !path.ends_with(format!("{:020}.report", w.report().seq)) {
            std::fs::remove_file(path).unwrap();
        }
    }
    w.provider.lock().put("nightly", "r/hidden", vec![], true);
    w.tick(DAY);
    w.database(db, "good 2").await;
    w.note(retired).await;
    w.retired.insert(Subject::Item(retired));
    w
}

fn reports(w: &World) -> Vec<KeeperReport> {
    let all = std::fs::read_dir(&w.setup.report_dir).unwrap();
    let paths = all.map(|e| e.unwrap().path());
    let whole = paths.filter(|p| p.extension().is_some_and(|x| x == "report"));
    let read = whole.map(|p| {
        let bytes = std::fs::read(p).unwrap();
        KeeperReport::verify(&w.setup.signing.verifier(), &bytes).unwrap()
    });
    let mut all: Vec<_> = read.collect();
    all.sort_by_key(|r| r.seq);
    all
}

fn gone(r: &KeeperReport) -> jkbase_backup::report::Versions {
    jkbase_backup::report::Versions {
        copies: r.gone_copies.clone(),
        files: r.gone.clone(),
        hourly_files: r.gone_hourly.clone(),
        others: r.gone_others.clone(),
    }
}

fn names_it(v: &jkbase_backup::report::Versions, key: &str, version: &str) -> bool {
    let file = names::parse_object(key);
    v.copies
        .iter()
        .any(|c| c.record == key && c.version_id == version)
        || file.is_some_and(|id| v.files.contains(&id) || v.hourly_files.contains(&id))
        || v.others.contains(&label(key, version))
}

/// Of the versions deleted, those no report names as gone, nor, if `maybe`, as about to go.
fn untold(w: &World, reports: &[KeeperReport], maybe: bool) -> Vec<(String, String)> {
    let told = |k: &str, v: &str| {
        let mut all = reports.iter();
        all.any(|r| names_it(&gone(r), k, v) || (maybe && names_it(&r.deleting, k, v)))
    };
    let deleted = w.provider.lock().deleted.clone();
    deleted.into_iter().filter(|(k, v)| !told(k, v)).collect()
}

/// Nothing is told to have gone that is there.
fn no_lies(w: &World, reports: &[KeeperReport], what: &str) {
    let s = w.provider.lock();
    for r in reports {
        let gone = gone(r);
        for o in &s.objects {
            // Of a file's name, all versions must have gone.
            let named = names_it(&gone, &o.key, &o.version);
            assert!(!named, "{what}: {} is told gone", o.key);
        }
    }
}

/// After any harm to a run: whatever it deleted is in a report at once, at least as about to
/// go; after a healthy run, all that is due has gone and is told to have, and so is the large
/// deletion.
async fn told_whatever_fails(w: &mut World, saved: &Saved, due: &[(String, String)], harm: Harm) {
    let (_, _, steps) = harmed(w, harm, usize::MAX).await;
    let mut harmful = 0;
    for at in 1..=steps {
        saved.restore(w);
        let (end, hit, _) = harmed(w, harm, at).await;
        let Some(hit) = hit else { continue };
        harmful += 1;
        let what = format!("{harm:?} at step {at}, {hit}");
        w.check();
        let all = reports(w);
        assert_eq!(untold(w, &all, true), [], "{what}");
        no_lies(w, &all, &what);
        if let End::Done(o) = &end {
            // Tried again at once, or it doesn't matter.
            let made_good = (harm == Harm::Once || harm == Harm::Lost) && hit.starts_with("PUT");
            // Nobody waits for a record a person gave up.
            let given_up = hit.starts_with("GET /nightly/r/no?");
            let fine = made_good || given_up || hit == "remove the first report";
            assert!(fine || !o.problems.is_empty(), "{what}");
            assert_eq!(all.last(), Some(&o.report), "{what}");
        }
        let again = w.go().await.unwrap();
        w.check();
        let all = reports(w);
        no_lies(w, &all, &what);
        let unread = |a: &Alert| matches!(a, Alert::Keeper { message } if message.contains("last report can't be read"));
        // Then the report that named them stays, and the next says where to look.
        let looked = !all.iter().any(|r| r.alerts.iter().any(unread));
        assert_eq!(untold(w, &all, !looked), [], "{what}");
        assert!(again.report.deleting.is_empty(), "{what}");
        let deleted = w.provider.lock().deleted.clone();
        for d in due {
            // With the record of a newer copy unread, the one before it was the newest known, and
            // its lock was extended.
            let s = w.provider.lock();
            let mut there = s
                .objects
                .iter()
                .filter(|o| (&o.key, &o.version) == (&d.0, &d.1));
            let held = hit.starts_with("GET /nightly/r/") && there.any(|o| o.until > w.now);
            let still = format!("{d:?} is still there: {:?}", again.problems);
            assert!(held || deleted.contains(d), "{what}: {still}");
        }
        let email = all.iter().any(|r| r.large_deletion.is_some());
        assert!(email, "{what}: no email");
    }
    assert!(harmful > 10, "{harm:?}: only {harmful} steps");
}

/// What a run without harm deletes, some of every kind.
async fn all_due(w: &mut World, saved: &Saved) -> Vec<(String, String)> {
    let done = w.keep().await;
    let r = &done.report;
    assert!(r.large_deletion.is_some() && r.deleting.is_empty());
    assert!(!r.gone.is_empty() && !r.gone_copies.is_empty() && !r.gone_hourly.is_empty());
    let has = |start: &str| r.gone_others.iter().any(|o| o.starts_with(start));
    assert!(has("t/") && has("r/no@") && has("r/hidden@") && has("o/"));
    assert_eq!(untold(w, &reports(w), false), []);
    let due = w.provider.lock().deleted.clone();
    saved.restore(w);
    due
}

async fn harm(harm: Harm) {
    let mut w = full().await;
    let saved = Saved::of(&w);
    let due = all_due(&mut w, &saved).await;
    told_whatever_fails(&mut w, &saved, &due, harm).await;
}

#[tokio::test]
async fn told_if_any_step_fails() {
    harm(Harm::Once).await;
}

#[tokio::test]
async fn told_if_any_answer_is_lost() {
    harm(Harm::Lost).await;
}

#[tokio::test]
async fn told_if_the_disk_fills_up_at_any_step() {
    harm(Harm::DiskFull).await;
}

#[tokio::test]
async fn told_if_the_disk_dies_at_any_step() {
    harm(Harm::DiskDead).await;
}

#[tokio::test]
async fn told_if_the_provider_refuses_from_any_step_on() {
    harm(Harm::Refused).await;
}

#[tokio::test]
async fn told_if_killed_before_any_step() {
    harm(Harm::Kill).await;
}

#[tokio::test]
async fn told_if_killed_after_any_request() {
    harm(Harm::KillAfter).await;
}

/// A run killed halfway through deleting, and the one that is to tell of it harmed in turn.
#[tokio::test]
async fn told_if_the_next_run_fails_too() {
    let mut w = full().await;
    let saved = Saved::of(&w);
    let due = all_due(&mut w, &saved).await;
    let mut at = 0;
    let saved = loop {
        at += 1;
        saved.restore(&mut w);
        harmed(&w, Harm::KillAfter, at).await;
        if w.provider.lock().deleted.len() == due.len() / 2 {
            break Saved::of(&w);
        }
    };
    for harm in [Harm::Once, Harm::DiskFull, Harm::Kill, Harm::KillAfter] {
        told_whatever_fails(&mut w, &saved, &due, harm).await;
    }
}

/// Its log of parts can't be read, day after day: checks stop, and all that goes is told.
#[tokio::test]
async fn told_if_no_check_can_run() {
    let mut w = full().await;
    let parts = w.setup.state_dir.join("parts");
    std::fs::remove_file(&parts).unwrap();
    std::fs::create_dir(&parts).unwrap();
    for _ in 0..3 {
        let done = w.keep().await;
        let said = |p: &String| p.contains("checking was cut short");
        assert!(done.problems.iter().any(said), "{:?}", done.problems);
        w.tick(DAY);
    }
    assert!(!w.provider.lock().deleted.is_empty());
    assert_eq!(untold(&w, &reports(&w), false), []);
}

//! Parts that were lost are read again once they are back ([`crate::reread`]), and no others.

use super::*;
use crate::fake_s3::Object;
use crate::steps::HOOK;
use axum::http::Method;
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;

fn verdict(r: &KeeperReport, c: &Sent) -> Option<bool> {
    let v = r.verdicts.iter().find(|v| v.copy == c.name);
    v.map(|v| v.good)
}

/// A project's copy with three parts, told good, and the key of its list. It is the next day.
async fn project(w: &mut World) -> (Sent, Vec<FileRef>, String) {
    let mut parts = Vec::new();
    for n in 0..3 {
        parts.push(w.file(&format!("part {n}"), FileRole::Part).await);
    }
    let list = w.list(&parts).await;
    let key = names::object(&list.id);
    let c = w.files(ItemId::random(), 1, list, &parts).await;
    assert_eq!(verdict(&w.keep().await.report, &c), Some(true));
    w.tick(DAY);
    (c, parts, key)
}

fn take(w: &World, key: &str) -> Object {
    let mut s = w.provider.lock();
    let at = s.objects.iter().position(|o| o.key == key).unwrap();
    s.objects.remove(at)
}

/// The same name, version and size, and other bytes.
fn damaged(mut o: Object) -> Object {
    o.body.iter_mut().for_each(|b| *b ^= 0x55);
    o
}

/// A run, and which of `parts` it downloaded.
async fn reads(w: &World, parts: &[FileRef]) -> (KeeperReport, Vec<usize>) {
    let seen = Arc::new(Mutex::new(BTreeSet::new()));
    let (log, keys) = (seen.clone(), parts.iter().map(|p| names::object(&p.id)));
    let keys: Vec<String> = keys.collect();
    w.provider.lock().faults = Some(Box::new(move |_, m, path, q| {
        let part = keys.iter().position(|k| path.ends_with(k.as_str()));
        if let Some(n) = part.filter(|_| m == Method::GET && !q.contains("retention")) {
            log.lock().unwrap().insert(n);
        }
        None
    }));
    let r = w.go().await.unwrap().report;
    w.provider.lock().faults = None;
    let seen = seen.lock().unwrap().iter().copied().collect();
    (r, seen)
}

/// Also if its list went with it, and if the notes are lost in between.
#[tokio::test]
async fn a_part_back_damaged_makes_its_copy_bad() {
    for (with_list, lost_notes) in [(false, false), (false, true), (true, false), (true, true)] {
        let what = format!("list {with_list}, notes {lost_notes}");
        let mut w = World::new().await;
        let (c, parts, list) = project(&mut w).await;
        let part = take(&w, &names::object(&parts[1].id));
        let list = with_list.then(|| take(&w, &list));
        let r = w.go().await.unwrap().report;
        assert_eq!(verdict(&r, &c), Some(false), "{what}");
        if lost_notes {
            std::fs::remove_file(w.setup.state_dir.join("notes")).unwrap();
        }
        let back = list.into_iter().chain([damaged(part)]);
        w.provider.lock().objects.extend(back);
        for day in 0..10 {
            w.tick(DAY);
            let r = w.go().await.unwrap().report;
            assert_eq!(verdict(&r, &c), Some(false), "{what}, day {day}");
        }
    }
}

/// One lost part costs one download, and a listing that isn't whole none.
#[tokio::test]
async fn only_what_was_missing_is_read_again() {
    let mut w = World::new().await;
    let (c, parts, list) = project(&mut w).await;
    // A newer copy names the first two parts as well.
    let newer = w.list(&parts[..2]).await;
    let Subject::Item(item) = c.item else {
        unreachable!()
    };
    let newer = w.files(item, 2, newer, &parts[..2]).await;
    assert_eq!(verdict(&w.keep().await.report, &newer), Some(true));

    // The provider's listing leaves out a part and the older copy's list, and both are there.
    w.tick(DAY);
    w.provider.lock().unlisted = Some(list.clone());
    let (key, mut hidden) = (names::object(&parts[1].id), None);
    w.provider.lock().faults = Some(Box::new(move |s, _, _, q| {
        if !q.contains("versions") {
            s.objects.extend(hidden.take());
        } else if let Some(at) = s.objects.iter().position(|o| o.key == key) {
            hidden = Some(s.objects.remove(at));
        }
        None
    }));
    assert!(w.go().await.unwrap().report.listed.is_none());
    w.provider.lock().unlisted = None;
    w.provider.lock().faults = None;
    w.tick(8 * DAY);
    let (r, read) = reads(&w, &parts).await;
    assert_eq!(verdict(&r, &c), Some(true));
    assert!(read.is_empty(), "{read:?}");

    w.tick(DAY);
    let part = take(&w, &names::object(&parts[1].id));
    let (r, read) = reads(&w, &parts).await;
    assert_eq!(
        (verdict(&r, &c), verdict(&r, &newer)),
        (Some(false), Some(false))
    );
    assert!(read.is_empty(), "{read:?}");
    w.provider.lock().objects.push(part);
    w.tick(DAY);
    let (r, read) = reads(&w, &parts).await;
    assert_eq!(
        (verdict(&r, &c), verdict(&r, &newer)),
        (Some(true), Some(true))
    );
    assert_eq!(read, [1]);

    // The older copy's list alone: its parts were there all along.
    w.tick(DAY);
    let gone = take(&w, &list);
    let (r, _) = reads(&w, &parts).await;
    assert_eq!(
        (verdict(&r, &c), verdict(&r, &newer)),
        (Some(false), Some(true))
    );
    w.provider.lock().objects.push(gone);
    w.tick(DAY);
    let (r, read) = reads(&w, &parts).await;
    assert_eq!(verdict(&r, &c), Some(true));
    assert!(read.is_empty(), "{read:?}");
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Harm {
    Fails,
    /// And nothing can be written from there on.
    DiskFull,
    Kills,
}

/// One step of the run that sees the loss fails, or the run is killed there, each step in turn: once a report has called the copy bad, no later one calls it good.
#[tokio::test]
async fn a_loss_told_by_a_run_that_failed_is_read_again() {
    for harm in [Harm::Fails, Harm::DiskFull, Harm::Kills] {
        let (mut told, mut at) = (0, 0);
        loop {
            at += 1;
            let mut w = World::new().await;
            let (c, parts, _) = project(&mut w).await;
            let part = take(&w, &names::object(&parts[1].id));
            let steps = Arc::new(Mutex::new(0));
            let n = steps.clone();
            let hook = move |what: &'static str| {
                let mut n = n.lock().unwrap();
                *n += 1;
                let spared = what.starts_with("read") || what.starts_with("remove");
                if harm == Harm::Kills && *n == at {
                    std::panic::resume_unwind(Box::new("killed"));
                }
                match *n == at || (harm == Harm::DiskFull && *n > at && !spared) {
                    true => Err(std::io::Error::other("no luck")),
                    false => Ok(()),
                }
            };
            HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
            drop(AssertUnwindSafe(w.go()).catch_unwind().await);
            HOOK.with(|h| *h.borrow_mut() = None);
            let last = crate::outbox::last(&w.setup.report_dir, &w.setup.signing);
            let bad = verdict(&last.unwrap().unwrap(), &c) == Some(false);
            told += usize::from(bad);
            w.provider.lock().objects.push(damaged(part));
            for day in 0..2 {
                w.tick(DAY);
                let r = w.go().await.unwrap().report;
                if bad {
                    assert_eq!(
                        verdict(&r, &c),
                        Some(false),
                        "{harm:?}, step {at}, day {day}"
                    );
                }
            }
            if at > *steps.lock().unwrap_or_else(|e| e.into_inner()) {
                break;
            }
        }
        assert!(told > 1 && at > 10, "{harm:?}: {told} of {at}");
    }
}

/// What is wrong with something on the day the part is gone.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fate {
    There,
    Gone,
    /// Listed, and the provider won't serve it.
    Refused,
    /// Listed in another size.
    Resized,
}

/// And with that day's run.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Run {
    Whole,
    /// Its notes are lost afterwards.
    NotesLost,
    /// Killed as soon as the loss is marked.
    Killed,
    WrongClock,
}

fn refuse(w: &World, key: &str) {
    let key = key.to_string();
    w.provider.lock().faults = Some(Box::new(move |_, m, path, q| {
        let hit = m == Method::GET && path.ends_with(&key) && !q.contains("retention");
        hit.then_some(crate::fake_s3::Fault::Refuse)
    }));
}

async fn loss_day(w: &World, run: Run) -> Option<KeeperReport> {
    if run == Run::WrongClock {
        let o = super::run(&w.setup, Some(&w.reader), w.now + 3600).await;
        let o = o.unwrap();
        assert!(o.problems.iter().any(|p| p.contains("the clock says")));
        return Some(o.report);
    }
    if run == Run::Killed {
        let marked = std::cell::Cell::new(false);
        let hook = move |what: &'static str| {
            if marked.replace(marked.get() || what == "change the log of parts") {
                std::panic::resume_unwind(Box::new("killed"));
            }
            Ok(())
        };
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
        let ran = AssertUnwindSafe(w.go()).catch_unwind().await;
        HOOK.with(|h| *h.borrow_mut() = None);
        assert!(ran.is_err());
        return None;
    }
    let r = w.go().await.unwrap().report;
    if run == Run::NotesLost {
        std::fs::remove_file(w.setup.state_dir.join("notes")).unwrap();
    }
    Some(r)
}

/// A part goes, and with it the record, the list, both or neither, or they can't be read. They
/// come back on the same day or on two. No report calls the copy good before the part was read.
async fn read_again_whatever_went_with_it(record: Fate) {
    use Fate::*;
    let mut days = [(1, 1), (1, 2), (2, 1)].into_iter().cycle();
    for list in [There, Gone, Refused, Resized] {
        // Only one can be refused at a time.
        if record == Refused && list == Refused {
            continue;
        }
        for run in [Run::Whole, Run::NotesLost, Run::Killed, Run::WrongClock] {
            let back = days.next().unwrap();
            gone_and_back((record, list), run, back, false).await;
            if run == Run::Whole {
                gone_and_back((record, list), run, back, true).await;
            }
        }
    }
}

#[tokio::test]
async fn a_part_gone_alone_or_with_its_list_is_read_again() {
    read_again_whatever_went_with_it(Fate::There).await;
}

#[tokio::test]
async fn a_part_gone_with_its_record_is_read_again() {
    read_again_whatever_went_with_it(Fate::Gone).await;
}

#[tokio::test]
async fn a_part_gone_while_its_record_is_not_served_is_read_again() {
    read_again_whatever_went_with_it(Fate::Refused).await;
}

/// `back`: on which day the part is, and on which the others. `sound`: it is what it was.
async fn gone_and_back((record, list): (Fate, Fate), run: Run, back: (u64, u64), sound: bool) {
    use Fate::*;
    let (part_day, others_day) = back;
    let what = format!("record {record:?}, list {list:?}, {run:?}, back {back:?}, sound {sound}");
    let mut w = World::new().await;
    let (c, parts, list_key) = project(&mut w).await;
    let part = take(&w, &names::object(&parts[1].id));
    let mut others = Vec::new();
    for (key, fate) in [(&c.name.record, record), (&list_key, list)] {
        match fate {
            There => {}
            Refused => refuse(&w, key),
            Gone => others.push(take(&w, key)),
            Resized => {
                let o = take(&w, key);
                let mut longer = o.clone();
                longer.body.push(0);
                w.provider.lock().objects.push(longer);
                others.push(o);
            }
        }
    }
    if list == Resized {
        // And so is the part.
        let mut longer = part.clone();
        longer.body.push(0);
        w.provider.lock().objects.push(longer);
    }
    let r = loss_day(&w, run).await;
    let good = r.is_some_and(|r| verdict(&r, &c) == Some(true));
    assert!(!good, "{what}");
    let mut part = Some(if sound { part } else { damaged(part) });
    let mut last = None;
    let mut read = BTreeSet::new();
    for day in 1..5 {
        w.tick(DAY);
        if day == part_day {
            let mut s = w.provider.lock();
            let key = names::object(&parts[1].id);
            s.objects.retain(|was| was.key != key);
            s.objects.extend(part.take());
        }
        let refused = record == Refused || list == Refused;
        let r = if day < others_day && refused {
            w.go().await.unwrap().report
        } else {
            let back = if day < others_day { 0 } else { others.len() };
            for o in others.drain(..back) {
                let mut s = w.provider.lock();
                s.objects.retain(|was| was.key != o.key);
                s.objects.push(o);
            }
            let (r, now) = reads(&w, &parts).await;
            read.extend(now);
            r
        };
        last = verdict(&r, &c);
        let ok = last != Some(true) || (sound && read.contains(&1));
        assert!(ok, "{what}, day {day}");
    }
    assert_eq!(last, Some(sound), "{what}");
    assert!(read.contains(&1), "{what}");
    assert_eq!(read.len(), 1, "{what}: {read:?}");
}

/// The same for what every check reads: a main file that goes with its record, and a copy of the
/// control store, which is all one file.
#[tokio::test]
async fn a_main_file_gone_with_its_record_is_read_again() {
    for control in [false, true] {
        for sound in [false, true] {
            let mut w = World::new().await;
            let c = match control {
                true => w.control("good").await,
                false => w.database(ItemId::random(), "good").await,
            };
            assert_eq!(verdict(&w.keep().await.report, &c), Some(true));
            w.tick(DAY);
            let main = match control {
                true => &c.name.record,
                false => &c.files[0].0,
            };
            let main = take(&w, main);
            let record = (!control).then(|| take(&w, &c.name.record));
            w.go().await.unwrap();
            let main = if sound { main } else { damaged(main) };
            w.provider
                .lock()
                .objects
                .extend(record.into_iter().chain([main]));
            for day in 0..3 {
                w.tick(DAY);
                let seen = w.reader.seen.lock().unwrap().len();
                let r = w.go().await.unwrap().report;
                assert_eq!(verdict(&r, &c), Some(sound), "control {control}, day {day}");
                // Once is enough.
                let checks = w.reader.seen.lock().unwrap().len() - seen;
                assert_eq!(checks, usize::from(sound && day == 0));
            }
        }
    }
}

/// A part and its record were gone, and are back, the part damaged, on a day whose listing leaves
/// something else out: that is enough to tell the copy bad.
#[tokio::test]
async fn a_part_back_in_a_listing_that_is_not_whole_makes_its_copy_bad() {
    let mut w = World::new().await;
    let (c, parts, _) = project(&mut w).await;
    let (_, _, other_list) = project(&mut w).await;
    let part = take(&w, &names::object(&parts[1].id));
    let record = take(&w, &c.name.record);
    w.go().await.unwrap();
    w.provider.lock().objects.extend([record, damaged(part)]);
    w.tick(DAY);
    w.provider.lock().unlisted = Some(other_list);
    let r = w.go().await.unwrap().report;
    assert!(r.listed.is_none());
    assert_eq!(verdict(&r, &c), Some(false));
}

/// A part and its record are back, the part damaged, on the day another's loss can't be marked, so
/// that the log goes: what was marked in it still counts that day.
#[tokio::test]
async fn marks_count_on_the_day_their_log_is_removed() {
    let mut w = World::new().await;
    let (c, parts, _) = project(&mut w).await;
    let (_, others, _) = project(&mut w).await;
    let part = take(&w, &names::object(&parts[1].id));
    let record = take(&w, &c.name.record);
    w.go().await.unwrap();
    w.provider.lock().objects.extend([record, damaged(part)]);
    take(&w, &names::object(&others[0].id));
    w.tick(DAY);
    let hook = |what: &'static str| match what == "change the log of parts" {
        true => Err(std::io::Error::other("no luck")),
        false => Ok(()),
    };
    HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    let o = w.go().await;
    HOOK.with(|h| *h.borrow_mut() = None);
    let o = o.unwrap();
    assert!(o.problems.iter().any(|p| p.contains("and was removed")));
    assert_eq!(verdict(&o.report, &c), Some(false));
}

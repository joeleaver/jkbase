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

    // The older copy's list alone: the third part is the only one no other list names.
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
    assert_eq!(read, [2]);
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

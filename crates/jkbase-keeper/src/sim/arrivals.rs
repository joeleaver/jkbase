//! Copies that arrive while the keeper works: during a run far longer than two clocks may
//! differ, and at every point of a listing.

use super::*;
use crate::fake_s3::Object;
use axum::http::Method;
use jkbase_backup::report::Deletion;

fn blocked(o: &Outcome) -> String {
    match &o.report.deletion {
        Deletion::Blocked(why) => why.join("; "),
        _ => String::new(),
    }
}

/// Every run is long and a copy arrives in it: that copy isn't from the future, and what is due
/// goes.
#[tokio::test]
async fn a_long_run_still_deletes() {
    let mut w = World::new().await;
    let first = w.control("good").await;
    w.keep().await;
    for day in 0..45 {
        w.tick(DAY);
        let arrived = Arc::new(Mutex::new(None));
        let (first, put) = (first.clone(), arrived.clone());
        let body = {
            let s = w.provider.lock();
            let mut all = s.objects.iter();
            all.find(|o| o.key == names::CONTROL_STORE)
                .unwrap()
                .body
                .clone()
        };
        w.provider.lock().faults = Some(Box::new(move |s, _, _, q| {
            let mut put = put.lock().unwrap();
            if put.is_none() && q.contains("prefix=r") {
                s.now += 3 * 3600;
                let version_id = s.put("nightly", names::CONTROL_STORE, body.clone(), false);
                let mut c = first.clone();
                (c.name.version_id, c.uploaded) = (version_id, s.now);
                *put = Some(c);
            }
            None
        }));
        let done = w.keep().await;
        w.provider.lock().faults = None;
        w.sent.push(arrived.lock().unwrap().take().unwrap());
        assert_eq!(done.report.deletion, Deletion::On, "day {day}");
    }
    assert!(!w.there(&first));
    // One dated beyond what two clocks may differ still stops it.
    let far = w.control("good").await;
    for o in &mut w.provider.lock().objects {
        if o.version == far.name.version_id {
            o.uploaded += 2 * DAY;
        }
    }
    assert!(blocked(&w.go().await.unwrap()).contains("future"));
}

/// An old part nothing names any more, its lock over, and a copy that names it again under a new
/// list, sent but held back.
struct Held {
    copy: Sent,
    files: Vec<Object>,
    record: Object,
    part: FileRef,
    /// Old too, and nobody's: it must go.
    junk: FileRef,
}

async fn held() -> (World, Held) {
    let mut w = World::new().await;
    w.database(ItemId::random(), "good").await;
    let part = w.file("part", FileRole::Part).await;
    let junk = w.file("junk", FileRole::Part).await;
    w.setup.deletion = false;
    w.quiet(31).await;
    w.setup.deletion = true;
    w.provider.lock().page = 1;
    let n = w.provider.lock().objects.len();
    let list = w.list(std::slice::from_ref(&part)).await;
    let copy = w
        .files(ItemId::random(), 1, list, std::slice::from_ref(&part))
        .await;
    let mut files = w.provider.lock().objects.split_off(n);
    let record = files.pop().unwrap();
    assert!(record.key == copy.name.record && files.len() == 2);
    let held = Held {
        copy,
        files,
        record,
        part,
        junk,
    };
    (w, held)
}

/// Whether the record, put in place before request `j`, was there when the last look before the
/// deletion of `file` began. (One that comes later can't be seen: the server names no part whose
/// lock is that near its end.)
fn was_to_be_seen(asked: &[(Method, String)], j: usize, file: &str) -> bool {
    let gone = |(m, what): &(Method, String)| m == Method::DELETE && what.contains(file);
    let Some(gone) = asked.iter().position(gone) else {
        return true;
    };
    let looks = |(_, what): &(Method, String)| {
        what.starts_with("/nightly/?") && what.contains("prefix=r") && !what.contains("key-marker")
    };
    let last = asked[..gone].iter().rposition(looks).unwrap();
    j <= last + 1
}

/// The copy's files appear before one request and its record before the same or a later one, for
/// every such pair. What it names stays, the listing is whole, and it is never called bad.
#[tokio::test]
async fn a_copy_written_at_any_point_of_a_run_keeps_its_old_part() {
    let (w, h) = held().await;
    let before = w.provider.lock().objects.clone();
    let notes = w.setup.state_dir.join("notes");
    let saved = std::fs::read(&notes).unwrap();
    let (mut i, mut j) = (1, 1);
    let (mut junk_went, mut seen) = (0, 0);
    loop {
        let asked = Arc::new(Mutex::new(Vec::new()));
        {
            let mut s = w.provider.lock();
            (s.objects, s.now) = (before.clone(), w.now);
            s.deleted.clear();
            let (files, record, asked) = (h.files.clone(), h.record.clone(), asked.clone());
            s.faults = Some(Box::new(move |s, m, p, q| {
                let mut asked = asked.lock().unwrap();
                asked.push((m.clone(), format!("{p}?{q}")));
                if asked.len() == i {
                    s.objects.extend(files.clone());
                }
                if asked.len() == j {
                    s.objects.push(record.clone());
                }
                None
            }));
        }
        std::fs::write(&notes, &saved).unwrap();
        let done = w.go().await.unwrap();
        if !w.there(&h.copy) {
            // The run was over before.
            if i == j {
                break;
            }
            (i, j) = (i + 1, i + 1);
            continue;
        }
        let what = format!("files before request {i}, record before {j}");
        if was_to_be_seen(&asked.lock().unwrap(), j, &names::object(&h.part.id)) {
            assert!(w.whole(&h.copy), "{what}: a part went");
            seen += 1;
        }
        assert_eq!(done.report.deletion, Deletion::On, "{what}");
        assert!(done.report.verdicts.iter().all(|v| v.good), "{what}");
        let junk = names::object(&h.junk.id);
        junk_went += usize::from(!w.provider.lock().has(&junk, &h.junk.version_id));
        j += 1;
    }
    w.provider.lock().faults = None;
    assert!(
        i > 20 && seen > 100 && junk_went > 100,
        "{i} {seen} {junk_went}"
    );
}

/// The provider's listing leaves out a part list that is there: nothing goes, nothing is called
/// bad or said to be gone, and all goes on once the listing is whole.
#[tokio::test]
async fn a_listing_that_leaves_out_a_part_list_deletes_nothing() {
    let (mut w, h) = held().await;
    let list = h.files[0].key.clone();
    {
        let mut s = w.provider.lock();
        s.objects.extend(h.files.clone());
        s.objects.push(h.record.clone());
        s.unlisted = Some(list);
    }
    let done = w.quiet(10).await;
    let name = &h.copy.name.record;
    assert!(blocked(&done).contains(name), "{}", blocked(&done));
    assert!(w.provider.lock().deleted.is_empty());
    assert!(done.report.listed.is_none() && done.report.verdicts.iter().all(|v| v.good));
    w.provider.lock().unlisted = None;
    let done = w.quiet(1).await;
    assert_eq!(done.report.deletion, Deletion::On);
    let junk = names::object(&h.junk.id);
    assert!(w.whole(&h.copy) && !w.provider.lock().has(&junk, &h.junk.version_id));
}

//! A server that lies: bad copies, false notes, reused names. It holds the public keys and may
//! add anything, and must not be able to make a good copy go.

use super::*;
use jkbase_backup::report::{Alert, Deletion};

/// Sixty nights of bad copies on top of a good one.
#[tokio::test]
async fn bad_newer_copies_never_push_out_the_good_one() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    let good = w
        .files(item, 1, list.clone(), std::slice::from_ref(&part))
        .await;
    w.keep().await;
    for day in 0..60 {
        w.tick(DAY);
        let main = w.file("junk", FileRole::Main).await;
        let gone = {
            let mut f = part.clone();
            f.version_id = "v999999".into();
            f
        };
        // In turn: one that doesn't open, one naming a file that isn't there, one with a wrong
        // key, one naming a file twice.
        let mut wrong_key = part.clone();
        wrong_key.key = w.key.object_key(&main.id);
        let good_main = w.file("good", FileRole::Main).await;
        let files = match day % 4 {
            0 => vec![main, list.clone()],
            1 => vec![good_main, gone],
            2 => vec![good_main, wrong_key],
            _ => vec![good_main, list.clone(), part.clone()],
        };
        let r = CopyRecord::new_files(item, 99, CopySchedule::Nightly, w.now, files);
        w.nightly.send_record(&r).await.unwrap();
        let done = w.keep().await;
        let good_ones: Vec<_> = done.report.verdicts.iter().filter(|v| v.good).collect();
        assert_eq!(good_ones.len(), 1, "day {day}");
        assert_eq!(good_ones[0].copy, good.name);
        assert_eq!(done.report.deletion, Deletion::On, "day {day}");
    }
    assert!(w.whole(&good));
    // The bad ones went after their 30 days, all the same.
    assert!(w.provider.lock().objects.len() < 150);
}

/// A note for a live item: the next copy overrules it for good, and a person is told.
#[tokio::test]
async fn a_false_note_is_overruled_by_the_next_copy() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let subject = Subject::Item(db);
    let good = w.database(db, "good").await;
    w.quiet(3).await;
    let note = w.note(db).await;
    w.quiet(1).await;
    // This one is bad, and so are all that follow: the old one is still what counts.
    w.database(db, "bad").await;
    let done = w.quiet(1).await;
    assert!(done.report.alerts.contains(&Alert::NoteIgnored { subject }));
    // The bad copy's 30 days end, and the note must not hold again.
    let done = w.quiet(80).await;
    assert!(w.whole(&good));
    assert!(!w.provider.lock().has(&note.0, &note.1));
    assert!(!done.report.alerts.contains(&Alert::NoteIgnored { subject }));
}

/// No note can name the control store: a hostile one can only guess at an item id.
#[tokio::test]
async fn the_control_store_cannot_be_retired() {
    let mut w = World::new().await;
    let c = w.control("good").await;
    w.keep().await;
    for _ in 0..3 {
        w.note(ItemId::random()).await;
        w.control("bad").await;
        w.tick(60);
    }
    w.quiet(80).await;
    assert!(w.whole(&c));
    assert_eq!(w.sent.iter().filter(|c| w.there(c)).count(), 1);
}

/// A second version under a used name replaces nothing, and goes in its own time.
#[tokio::test]
async fn a_reused_name_replaces_nothing() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let good = w.database(db, "good").await;
    w.keep().await;
    w.tick(DAY);
    let (file, record) = (good.files[0].0.clone(), good.name.record.clone());
    let (junk, again) = {
        let mut s = w.provider.lock();
        let a = s.put("nightly", &file, b"junk".to_vec(), false);
        // The very same record again: a second copy, equally good, and the newer one.
        let body = s.get(&record, &good.name.version_id).unwrap().body.clone();
        (a, s.put("nightly", &record, body, false))
    };
    let mut newer = good.clone();
    newer.name.version_id = again;
    newer.uploaded = w.now;
    w.sent.push(newer.clone());
    let done = w.quiet(40).await;
    assert!(w.whole(&newer) && !w.there(&good));
    assert!(!w.provider.lock().has(&file, &junk));
    // The name still holds a version, so the file isn't reported gone.
    let id = names::parse_object(&file).unwrap();
    assert!(done.report.listed.unwrap().contains(&id));
}

/// Delete markers hide nothing from the keeper, and go.
#[tokio::test]
async fn delete_markers_are_removed() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let good = w.database(db, "good").await;
    w.quiet(1).await;
    {
        let mut s = w.provider.lock();
        for key in [&good.files[0].0, &good.name.record] {
            s.put("nightly", key, vec![], true);
        }
    }
    let done = w.quiet(1).await;
    assert!(w.whole(&good) && done.report.verdicts[0].good);
    assert!(w.provider.lock().objects.iter().all(|o| !o.marker));
}

/// A record nobody can open could name anything: nothing goes until a person gives it up.
#[tokio::test]
async fn an_unreadable_record_stops_deletion_until_discarded() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let old = w.database(db, "good 1").await;
    w.keep().await;
    w.tick(DAY);
    w.database(db, "good 2").await;
    let name = names::new_record();
    let version = w
        .provider
        .lock()
        .put("nightly", &name, b"junk".to_vec(), false);
    let done = w.quiet(40).await;
    assert!(matches!(done.report.deletion, Deletion::Blocked(_)));
    assert!(w.there(&old) && w.provider.lock().deleted.is_empty());
    w.setup.discard.insert(crate::view::at(&name, &version));
    w.quiet(1).await;
    assert!(!w.there(&old) && !w.provider.lock().has(&name, &version));
}

/// An hourly record in the nightly bucket, and the other way round: neither counts as a copy.
#[tokio::test]
async fn a_record_in_the_wrong_bucket_is_no_copy() {
    let mut w = World::new().await;
    let item = ItemId::random();
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    let good = w
        .files(item, 1, list.clone(), std::slice::from_ref(&part))
        .await;
    w.quiet(1).await;
    let main = w.file("good", FileRole::Main).await;
    let r = |s| CopyRecord::new_files(item, 2, s, w.now, vec![main.clone(), list.clone()]);
    let (hourly, a) = w
        .nightly
        .send_record(&r(CopySchedule::Hourly))
        .await
        .unwrap();
    let (nightly, b) = w
        .hourly
        .send_record(&r(CopySchedule::Nightly))
        .await
        .unwrap();
    let done = w.quiet(1).await;
    assert_eq!(done.report.verdicts.len(), 1);
    w.quiet(35).await;
    let s = w.provider.lock();
    assert!(!s.has(&hourly, &a.version_id) && !s.has(&nightly, &b.version_id));
    drop(s);
    assert!(w.whole(&good));
}

/// Records from a newer server (a kind, format or field this program doesn't know), a damaged
/// one and one under an odd name: each stops all deletion while extension goes on, and the
/// alert names the object. With the record given up, deletion goes on.
#[tokio::test]
async fn a_record_not_understood_stops_deletion_and_is_named() {
    let mut w = World::new().await;
    let db = ItemId::random();
    let old = w.database(db, "good 1").await;
    let keeper = w.setup.identity.to_public();
    let text = {
        let s = w.provider.lock();
        let o = s.get(&old.name.record, &old.name.version_id).unwrap();
        let json = jkbase_seal::envelope::open(&w.setup.identity, &o.body).unwrap();
        String::from_utf8(json.to_vec()).unwrap()
    };
    let seal = |t: &str| jkbase_seal::envelope::seal(&[&keeper], t.as_bytes()).unwrap();
    let change = |from: &str, to: &str| {
        assert!(text.contains(from), "{text}");
        seal(&text.replacen(from, to, 1))
    };
    let mut damaged = seal(&text);
    let at = damaged.len() - 9;
    damaged[at] ^= 1;
    let odd = [
        (names::new_record(), change("\"database\"", "\"app-disk\"")),
        (names::new_record(), change("\"format\":1", "\"format\":2")),
        (names::new_record(), change("{", "{\"new\":1,")),
        (names::new_record(), damaged),
        ("r/odd\u{e9}name".into(), seal(&text)),
    ];
    w.keep().await;
    w.tick(DAY);
    w.database(db, "good 2").await;
    w.setup.deletion = false;
    w.quiet(34).await;
    w.setup.deletion = true;
    for (key, body) in odd {
        let version = {
            let mut s = w.provider.lock();
            s.extended.clear();
            s.put("nightly", &key, body, false)
        };
        let done = w.quiet(2).await;
        assert!(
            matches!(done.report.deletion, Deletion::Blocked(_)),
            "{key}"
        );
        assert!(
            w.provider.lock().deleted.is_empty() && w.there(&old),
            "{key}"
        );
        assert!(!w.provider.lock().extended.is_empty(), "{key}");
        let name = crate::view::at(&key.replace('\u{e9}', "?"), &version);
        let told = |a: &Alert| matches!(a, Alert::Keeper { message } if message.contains(&name));
        assert!(done.report.alerts.iter().any(told), "{key}");
        w.setup.discard.insert(crate::view::at(&key, &version));
    }
    w.quiet(1).await;
    assert!(!w.there(&old));
}

/// An object the operator knows of isn't a problem until its day; one beside it is.
#[tokio::test]
async fn an_expected_name_is_not_reported_until_its_day() {
    let mut w = World::new().await;
    w.database(ItemId::random(), "good").await;
    for name in ["setup-test/hello", "unknown"] {
        let mut s = w.provider.lock();
        s.put("nightly", name, b"x".to_vec(), false);
    }
    let until = (START / DAY + 2) * DAY;
    w.setup.expected.insert("setup-test/hello".into(), until);
    let told = |o: Outcome| {
        let mut lines = o.problems.into_iter();
        lines.find(|p| p.contains("no program of ours")).unwrap()
    };
    let line = told(w.keep().await);
    assert!(
        line.starts_with("1 names") && line.contains("is unknown@"),
        "{line}"
    );
    let line = told(w.quiet(2).await);
    assert!(line.starts_with("2 names"), "{line}");
}

/// Junk by the hundred: deletion stops, and the report stays short.
#[tokio::test]
async fn much_junk_gives_a_short_report() {
    let mut w = World::new().await;
    w.database(ItemId::random(), "good").await;
    for _ in 0..300 {
        let mut s = w.provider.lock();
        s.put("nightly", &names::new_record(), b"junk".to_vec(), false);
    }
    let r = w.keep().await.report;
    assert!(r.alerts.len() < 40, "{}", r.alerts.len());
    let count =
        |a: &Alert| matches!(a, Alert::Keeper { message } if message.contains("300 records"));
    assert!(r.alerts.iter().any(count));
}

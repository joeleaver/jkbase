//! Whole runs against a provider in memory: what may stop a deletion, what it leaves alone, and
//! what counts as a verdict. The rules themselves are tested in [`crate::rules`].

use super::*;
use crate::checker::{CopyFiles, CopyKind, Good, Outcome as Answer};
use crate::fake_s3::{Provider, client};
use crate::view::DAY;
use async_trait::async_trait;
use axum::http::Method;
use jkbase_backup::report::ReportKey;
use jkbase_backup::{CopyRecord, CopySchedule, FileRef, FileRole, ItemId, ItemKind, Sender, names};
use jkbase_s3::StorageClass;
use jkbase_seal::{DataKey, Encoding, Identity};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

const START: u64 = 20_000 * DAY + 3 * 3600;

/// A keeper of the buckets at `url`, its state under `dir`.
pub(crate) fn setup(url: &str, dir: &Path) -> Setup {
    let state = dir.join("state");
    std::fs::create_dir_all(state.join("reports")).unwrap();
    Setup {
        nightly: client(url, "nightly"),
        hourly: Some(client(url, "hourly")),
        identity: Identity::generate(),
        signing: ReportKey::generate(),
        report_dir: state.join("reports"),
        state_dir: state,
        deletion: true,
        check_bytes: 1 << 30,
        check_secs: 3600,
        keep_free: 0,
        check_socket: "/nonexistent".into(),
        check_mem_mib: 0,
        discard: BTreeSet::new(),
        expected: Default::default(),
    }
}

/// A copy opens if its main file starts with `good`; `late` can't be told. It knows no disks.
struct Reader;

#[async_trait]
impl Checker for Reader {
    fn knows(&self, kind: CopyKind) -> bool {
        kind != CopyKind::Item(ItemKind::Disk)
    }

    async fn check(&self, c: CopyFiles<'_>, _: Duration) -> Answer {
        let main = std::fs::read(c.main).unwrap();
        if main.starts_with(b"good") {
            Answer::Good(Good {
                what: String::new(),
                newest_may_be_missing: false,
                whole_store: false,
            })
        } else if main.starts_with(b"late") {
            Answer::CouldNotTell("no room for a VM".into())
        } else {
            Answer::Bad("it doesn't open".into())
        }
    }
}

/// Key and version.
type Name = (String, String);

/// A copy as it was sent.
struct Sent {
    record: Name,
    /// Every file a restore of it needs, its main file first.
    files: Vec<Name>,
}

struct World {
    provider: Arc<Provider>,
    setup: Setup,
    nightly: Sender,
    key: DataKey,
    dir: tempfile::TempDir,
}

fn name(f: &FileRef) -> Name {
    (names::object(&f.id), f.version_id.clone())
}

impl World {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (provider, url) = Provider::serve(START).await;
        let setup = setup(&url, dir.path());
        let to = vec![setup.identity.to_public(), Identity::generate().to_public()];
        let class = StorageClass::InfrequentAccess;
        let nightly = Sender::new(client(&url, "nightly"), to, class, dir.path().into()).unwrap();
        Self {
            provider,
            setup,
            nightly,
            key: DataKey::generate(),
            dir,
        }
    }

    async fn file(&self, text: &str, role: FileRole) -> FileRef {
        let src = self.dir.path().join("src");
        std::fs::write(&src, text).unwrap();
        let sent = self
            .nightly
            .send_file(&self.key, &src, Encoding::Zstd, role);
        sent.await.unwrap()
    }

    async fn record(&self, r: &CopyRecord, parts: &[FileRef]) -> Sent {
        let (key, put) = self.nightly.send_record(r).await.unwrap();
        Sent {
            record: (key, put.version_id),
            files: r.files.iter().chain(parts).map(name).collect(),
        }
    }

    /// A copy of a project's files: its index, and a list naming `parts`.
    async fn files(&self, item: ItemId, seq: u64, parts: &[FileRef]) -> Sent {
        let main = self.file("good", FileRole::Main).await;
        let list = self.nightly.send_part_list(&self.key, parts.to_vec());
        let files = vec![main, list.await.unwrap()];
        let now = self.provider.lock().now;
        let r = CopyRecord::new_files(item, seq, CopySchedule::Nightly, now, files);
        self.record(&r, parts).await
    }

    /// A copy of an item of its own: one main file, `text`.
    async fn one(&self, kind: ItemKind, text: &str) -> Sent {
        let main = self.file(text, FileRole::Main).await;
        let now = self.provider.lock().now;
        let r = CopyRecord::new(ItemId::random(), kind, now, vec![main]);
        self.record(&r, &[]).await
    }

    /// Let `secs` go by, and say what time it is.
    fn tick(&self, secs: u64) -> u64 {
        let mut s = self.provider.lock();
        s.now += secs;
        s.now
    }

    /// One run, a minute after whatever came before.
    async fn go(&self) -> Result<Outcome> {
        run(&self.setup, Some(&Reader), self.tick(60)).await
    }

    /// Refuse each request this is true of.
    fn refuse(&self, which: impl Fn(&Method, &str, &str) -> bool + Send + 'static) {
        self.provider.lock().faults = Some(Box::new(move |_, m, path, q| which(m, path, q)));
    }

    fn there(&self, (key, version): &Name) -> bool {
        self.provider.lock().has(key, version)
    }

    fn whole(&self, c: &Sent) -> bool {
        self.there(&c.record) && c.files.iter().all(|f| self.there(f))
    }
}

/// Two copies of a project's files, both checked and told good: `old`, due since a day, with a
/// part of its own and one that `new` names too.
struct Due {
    w: World,
    item: ItemId,
    own: FileRef,
    old: Sent,
    new: Sent,
}

async fn with_one_due() -> Due {
    let (w, item) = (World::new().await, ItemId::random());
    let own = w.file("own", FileRole::Part).await;
    let shared = w.file("shared", FileRole::Part).await;
    let old = w.files(item, 1, &[own.clone(), shared.clone()]).await;
    w.go().await.unwrap();
    w.tick(DAY);
    let new = w.files(item, 2, &[shared]).await;
    w.go().await.unwrap();
    w.tick(31 * DAY);
    Due {
        w,
        item,
        own,
        old,
        new,
    }
}

fn blocked(done: &Outcome) -> bool {
    matches!(done.report.deletion, Deletion::Blocked(_))
}

/// Whatever couldn't be read, or read clearly, any one thing of it keeps everything there.
#[tokio::test]
async fn an_unclear_or_incomplete_answer_deletes_nothing() {
    let Due { w, old, new, .. } = with_one_due().await;
    w.provider.lock().page = 3;
    type Which = fn(&Method, &str, &str) -> bool;
    let asked: [(&str, Which); 6] = [
        ("a later page", |_, _, q| q.contains("key-marker=o")),
        ("the hourly bucket", |_, p, q| {
            p == "/hourly/" && q.contains("versions")
        }),
        ("a bucket's lock", |_, _, q| q.contains("object-lock")),
        ("a file's lock", |m, p, q| {
            m == Method::GET && p.starts_with("/nightly/o/") && q.contains("retention")
        }),
        ("a record", |m, p, q| {
            m == Method::GET && p.starts_with("/nightly/r/") && !q.contains("retention")
        }),
        ("a part list", |m, p, q| {
            m == Method::GET && p.starts_with("/nightly/o/") && !q.contains("retention")
        }),
    ];
    for (what, which) in asked {
        w.refuse(which);
        assert!(blocked(&w.go().await.unwrap()), "{what}");
        assert!(w.provider.lock().deleted.is_empty(), "{what}");
    }
    w.provider.lock().faults = None;

    // A record nobody can open could name any file.
    let junk = b"junk".to_vec();
    w.provider.lock().put("nightly", "r/junk", junk);
    assert!(blocked(&w.go().await.unwrap()));
    w.provider.lock().objects.retain(|o| o.key != "r/junk");

    // By a clock that is wrong nothing is locked either, as no lock can be undone.
    let locked = w.provider.lock().extended.len();
    let wrong = w.tick(60) + 3600;
    let done = run(&w.setup, Some(&Reader), wrong).await.unwrap();
    assert!(blocked(&done) && w.provider.lock().extended.len() == locked);

    assert!(w.whole(&old) && w.provider.lock().deleted.is_empty());
    let done = w.go().await.unwrap();
    assert_eq!(done.report.deletion, Deletion::On);
    assert!(!w.there(&old.record) && w.whole(&new));
}

/// Nothing goes before a report on disk names it, nor after the notes were lost until every item
/// is checked again; a copy's files stay while the copy does, and one still named stays anyway.
#[tokio::test]
async fn what_is_due_goes_once_it_was_told_and_files_after_their_copy() {
    let Due { w, old, new, .. } = with_one_due().await;
    // Neither report of the next run can be written.
    let now = w.provider.lock().now + 60;
    let reports = w.setup.report_dir.clone();
    let in_the_way = [now, now + 1].map(|n| reports.join(format!("{n:020}.new")));
    for dir in &in_the_way {
        std::fs::create_dir(dir).unwrap();
    }
    assert!(w.go().await.is_err());
    assert!(w.provider.lock().deleted.is_empty());
    for dir in &in_the_way {
        std::fs::remove_dir(dir).unwrap();
    }

    std::fs::remove_file(w.setup.state_dir.join("notes")).unwrap();
    let done = w.go().await.unwrap();
    let lost = |p: &String| p.contains("notes are lost");
    assert!(blocked(&done) && done.problems.iter().any(lost));
    assert!(w.provider.lock().deleted.is_empty());

    w.refuse(|m, p, _| m == Method::DELETE && p.starts_with("/nightly/r/"));
    let done = w.go().await.unwrap();
    assert!(w.whole(&old) && w.provider.lock().deleted.is_empty());
    assert!(done.deleted_files == 0 && done.report.gone_copies.is_empty());

    w.provider.lock().faults = None;
    let done = w.go().await.unwrap();
    assert_eq!(done.report.gone_copies.len(), 1);
    // Its index, its list and its own part, and not the one it shared.
    assert_eq!(done.deleted_files, 3);
    assert!(!old.files[..3].iter().any(|f| w.there(f)) && w.whole(&new));

    let s = w.provider.lock();
    assert!(!s.extended.is_empty());
    for (key, ahead) in &s.extended {
        assert!(*ahead <= 30 * DAY && key.starts_with("nightly/"), "{key}");
    }
    let kept = s.objects.iter().find(|o| o.key == new.record.0).unwrap();
    assert!(kept.until > s.now + 29 * DAY);
}

/// The server goes on sending: a copy that arrives between a run's listing and its deletions may
/// name an old file.
#[tokio::test]
async fn a_copy_that_arrives_during_a_run_keeps_what_it_names() {
    let Due {
        w, item, own, old, ..
    } = with_one_due().await;
    let part = name(&own);
    let late = w.files(item, 3, &[own]).await;
    {
        let mut s = w.provider.lock();
        let at = s.objects.iter().position(|o| o.key == late.record.0);
        let mut held = Some(s.objects.remove(at.unwrap()));
        s.faults = Some(Box::new(move |s, m, _, _| {
            if m == Method::DELETE {
                s.objects.extend(held.take());
            }
            false
        }));
    }
    w.go().await.unwrap();
    assert!(!w.there(&old.record) && !w.there(&old.files[0]));
    assert!(w.there(&part) && w.whole(&late));
}

/// A verdict is about bytes that were read, or a file missing from a whole listing. What couldn't
/// be fetched, or nobody here can judge, has none; and a file that was gone vouches for nothing
/// when it is back, until it is read again.
#[tokio::test]
async fn a_verdict_comes_only_from_what_was_read() {
    let w = World::new().await;
    let good = w.one(ItemKind::Database, "good").await;
    let junk = w.one(ItemKind::Database, "junk").await;
    let damaged = w.one(ItemKind::Database, "good").await;
    let missing = w.one(ItemKind::Database, "good").await;
    let late = w.one(ItemKind::Database, "late").await;
    let refused = w.one(ItemKind::Database, "good").await;
    let unknown = w.one(ItemKind::Disk, "good").await;
    let take = |c: &Sent| {
        let mut s = w.provider.lock();
        let at = s.objects.iter().position(|o| o.key == c.files[0].0);
        let mut o = s.objects.remove(at.unwrap());
        o.body.iter_mut().for_each(|b| *b ^= 0x55);
        o
    };
    let altered = take(&damaged);
    w.provider.lock().objects.push(altered);
    take(&missing);
    let path = format!("/nightly/{}", refused.files[0].0);
    w.refuse(move |_, p, q| p == path && !q.contains("retention"));

    let said = |done: &Outcome, c: &Sent| {
        let mut all = done.report.verdicts.iter();
        let v = all.find(|v| v.copy.record == c.record.0);
        v.map(|v| v.good)
    };
    let done = w.go().await.unwrap();
    assert_eq!(said(&done, &good), Some(true));
    for (what, c) in [
        ("junk", &junk),
        ("damaged", &damaged),
        ("missing", &missing),
    ] {
        assert_eq!(said(&done, c), Some(false), "{what}");
    }
    for (what, c) in [("late", &late), ("refused", &refused), ("a disk", &unknown)] {
        assert_eq!(said(&done, c), None, "{what}");
    }

    let altered = take(&good);
    assert_eq!(said(&w.go().await.unwrap(), &good), Some(false));
    w.provider.lock().objects.push(altered);
    assert_eq!(said(&w.go().await.unwrap(), &good), Some(false));
}

/// The switch: nothing goes, while every lock is still kept up.
#[tokio::test]
async fn with_deletion_off_nothing_goes_and_locks_are_still_extended() {
    let Due {
        mut w, old, new, ..
    } = with_one_due().await;
    w.setup.deletion = false;
    let done = w.go().await.unwrap();
    assert_eq!(done.report.deletion, Deletion::Off);
    assert!(w.provider.lock().deleted.is_empty() && w.whole(&old));
    {
        let s = w.provider.lock();
        let kept = s.objects.iter().find(|o| o.key == new.record.0).unwrap();
        assert!(kept.until > s.now + 29 * DAY);
    }
    w.setup.deletion = true;
    w.go().await.unwrap();
    assert!(!w.there(&old.record) && w.whole(&new));
}

fn alter(o: &mut crate::fake_s3::Object) {
    o.body.iter_mut().for_each(|b| *b ^= 0x55);
}

/// What the run said of this copy: good or not, nothing if it wasn't told of it.
fn said(done: &Outcome, c: &Sent) -> Option<bool> {
    let mut all = done.report.verdicts.iter();
    let v = all.find(|v| v.copy.record == c.record.0);
    v.map(|v| v.good)
}

/// A project's files are only as good as each of them: one altered makes the copy bad.
#[tokio::test]
async fn a_copy_with_an_altered_part_is_bad() {
    let w = World::new().await;
    let part = w.file("part", FileRole::Part).await;
    let c = w.files(ItemId::random(), 1, &[part]).await;
    {
        let mut s = w.provider.lock();
        let mut all = s.objects.iter_mut();
        alter(all.find(|o| o.key == c.files[2].0).unwrap());
    }
    assert_eq!(said(&w.go().await.unwrap(), &c), Some(false));
}

/// What went missing along with a copy's part, all of it back later and the part altered.
#[derive(Default)]
struct Gone {
    record: bool,
    list: bool,
    notes: bool,
}

/// A part that was gone and is back altered keeps the copy bad.
async fn never_good_again(gone: Gone) {
    let w = World::new().await;
    let part = w.file("part", FileRole::Part).await;
    let c = w.files(ItemId::random(), 1, &[part]).await;
    assert_eq!(said(&w.go().await.unwrap(), &c), Some(true));
    let take = |(key, _): &Name| {
        let mut s = w.provider.lock();
        let at = s.objects.iter().position(|o| o.key == *key);
        s.objects.remove(at.unwrap())
    };
    let mut part = take(&c.files[2]);
    let list = gone.list.then(|| take(&c.files[1]));
    let record = gone.record.then(|| take(&c.record));
    // Nobody can be told of a copy that isn't there.
    let while_gone = (!gone.record).then_some(false);
    assert_eq!(said(&w.go().await.unwrap(), &c), while_gone);
    if gone.notes {
        std::fs::remove_file(w.setup.state_dir.join("notes")).unwrap();
    }
    alter(&mut part);
    let back = list.into_iter().chain(record).chain([part]);
    w.provider.lock().objects.extend(back);
    for day in 0..3 {
        w.tick(DAY);
        let done = w.go().await.unwrap();
        assert_eq!(said(&done, &c), Some(false), "day {day}");
    }
}

#[tokio::test]
async fn a_lost_part_back_altered_is_never_good() {
    never_good_again(Gone::default()).await;
}

#[tokio::test]
async fn a_lost_part_back_altered_is_never_good_without_notes() {
    never_good_again(Gone {
        notes: true,
        ..Gone::default()
    })
    .await;
}

#[tokio::test]
async fn a_part_lost_with_the_list_is_never_good() {
    never_good_again(Gone {
        list: true,
        ..Gone::default()
    })
    .await;
}

#[tokio::test]
async fn a_part_lost_with_the_list_is_never_good_without_notes() {
    never_good_again(Gone {
        list: true,
        notes: true,
        ..Gone::default()
    })
    .await;
}

#[tokio::test]
async fn a_part_lost_with_the_record_is_never_good() {
    never_good_again(Gone {
        record: true,
        ..Gone::default()
    })
    .await;
}

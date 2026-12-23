//! The index copy a backup ships: only off-host versions, every table as decided, one
//! read transaction, numbers that match the counters.

use super::backup::*;
use super::snapshot::populated;
use super::*;
use crate::index::{Fate, LAYOUT, TABLE_FATES};

/// A copy's expected objects: `(bucket, key, meta)`, in key order.
type Named = Vec<(String, String, ObjectMeta)>;

async fn put(s: &ObjectStore, bucket: &str, key: &str, body: &[u8]) {
    s.put_object(bucket, key, body, "text/plain", None)
        .await
        .unwrap();
}

/// Every kind of key a copy meets, and what it should hold for each:
/// - `named` sent as is; `bk2/x` sent, in a second bucket; `mp` a sent two-part version;
/// - `over` sent, then overwritten: the sent version stands in;
/// - `demoted` sent, then overwritten as slow class (still local): the sent one stands in;
/// - `remote` slow class, moved: copied as is;
/// - `fresh` never sent, `slow` slow class still local, `half` with its file sent but the
///   version not yet named: none in the copy;
/// - `deleted` sent, then deleted; and an unfinished multipart upload.
pub(super) async fn mixed(dir: &Path) -> (ObjectStore, MemRemote, Named) {
    let remote = MemRemote::default();
    let s = ObjectStore::open(dir).unwrap();
    let mut want = Vec::new();
    for b in ["bkt", "bk2"] {
        s.create_bucket(b).await.unwrap();
    }
    let mut sent = async |s: &ObjectStore, b: &str, k: &str| {
        assert_eq!(send(s, b, k).await, MarkOutcome::Named);
        want.push((
            b.to_string(),
            k.to_string(),
            s.head_object(b, k).await.unwrap(),
        ));
    };
    put(&s, "bkt", "named", b"one").await;
    sent(&s, "bkt", "named").await;
    put(&s, "bk2", "x", b"other bucket").await;
    sent(&s, "bk2", "x").await;
    put(&s, "bkt", "over", b"v1").await;
    sent(&s, "bkt", "over").await;
    put(&s, "bkt", "over", b"v2 longer").await;
    put(&s, "bkt", "demoted", b"standard").await;
    sent(&s, "bkt", "demoted").await;
    put_class(&s, "bkt", "demoted", b"now slow", StorageClass::StandardIa).await;
    let up = s
        .create_multipart("bkt", "mp", "application/octet-stream", None)
        .await
        .unwrap();
    s.upload_part("bkt", &up, 1, &big(1)[..], None)
        .await
        .unwrap();
    s.upload_part("bkt", &up, 2, &b"tail"[..], None)
        .await
        .unwrap();
    s.complete_multipart("bkt", "mp", &up, &[1, 2])
        .await
        .unwrap();
    sent(&s, "bkt", "mp").await;
    put_class(&s, "bkt", "remote", b"cold bytes", StorageClass::StandardIa).await;
    assert_eq!(
        move_object(&s, &remote, "bkt", "remote").await,
        SwapOutcome::Swapped
    );
    want.push((
        "bkt".into(),
        "remote".into(),
        s.head_object("bkt", "remote").await.unwrap(),
    ));
    put(&s, "bkt", "fresh", b"never sent").await;
    put_class(&s, "bkt", "slow", b"slow local", StorageClass::StandardIa).await;
    put(&s, "bkt", "half", b"half sent").await;
    upload(&s, &job(&s, "bkt", "half").await).await;
    put(&s, "bkt", "deleted", b"bye").await;
    assert_eq!(send(&s, "bkt", "deleted").await, MarkOutcome::Named);
    s.delete_object("bkt", "deleted").await.unwrap();
    let open = s
        .create_multipart("bkt", "unfinished", "text/plain", None)
        .await
        .unwrap();
    s.upload_part("bkt", &open, 1, &big(2)[..], None)
        .await
        .unwrap();
    want.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    (s, remote, want)
}

/// What the mixed store's copy lists as not backed up, in key order.
fn mixed_not_backed_up() -> Vec<(&'static str, &'static str, StorageClass, bool)> {
    use StorageClass::{Standard, StandardIa};
    vec![
        ("bkt", "demoted", StandardIa, true),
        ("bkt", "fresh", Standard, false),
        ("bkt", "half", Standard, false),
        ("bkt", "over", Standard, true),
        ("bkt", "slow", StandardIa, false),
    ]
}

fn not_backed_up(v: &BackupView) -> Vec<(&str, &str, StorageClass, bool)> {
    v.not_backed_up
        .iter()
        .map(|n| {
            (
                n.bucket.as_str(),
                n.key.as_str(),
                n.storage_class,
                n.older_named,
            )
        })
        .collect()
}

/// Every object the store at `s` lists, `(bucket, key, meta)` in key order.
async fn listed(s: &ObjectStore) -> Named {
    let mut out = Vec::new();
    let mut buckets = s.list_buckets().await.unwrap();
    buckets.sort();
    for b in buckets {
        let page = s.list_objects(&b, "", None, 1000).await.unwrap();
        assert!(!page.is_truncated);
        out.extend(
            page.objects
                .into_iter()
                .map(|m| (b.clone(), m.key.clone(), m)),
        );
    }
    out
}

/// A fresh directory for a copy, and the copy's path in it as a root's index.
pub(super) fn copy_root(tag: &str) -> (PathBuf, PathBuf) {
    let d = root(tag);
    std::fs::create_dir_all(&d).unwrap();
    let ix = d.join(".index.redb");
    (d, ix)
}

/// The copy lists exactly the off-host versions; every local segment it names is a
/// part at its size, no remote one is; its numbers equal the counters and its own
/// recount; it reopens at this layout with nothing to send or move.
#[tokio::test]
async fn a_copy_names_exactly_what_is_off_host() {
    let dir = root("view-mixed");
    let (s, _remote, want) = mixed(&dir).await;
    let (out, dst) = copy_root("view-mixed-out");
    let view = s.backup_snapshot(&dst).await.unwrap();
    assert_eq!(view.seq, s.index_seq().await.unwrap());
    assert!(view.seq > 0 && view.change > 0);
    assert_eq!(
        (view.named_bytes, view.named_files),
        s.backup_named().await.unwrap()
    );
    assert_eq!(view.named_files, 5, "named, x, over, demoted, mp");
    assert_eq!(view.live_files, 9, "those, remote, fresh, slow, half");
    assert_eq!(not_backed_up(&view), mixed_not_backed_up());
    assert_eq!(view.not_backed_up_count, view.not_backed_up.len() as u64);
    // Read back from the copy a page of two at a time: every page resumes after the last.
    let view_parts = {
        let reader = crate::BackupCopyReader::open(&dst).unwrap();
        let mut all: Vec<crate::ViewPart> = Vec::new();
        loop {
            let page = reader
                .parts(all.last().map(|p| p.segment.as_str()), 2)
                .unwrap();
            if page.is_empty() {
                break;
            }
            all.extend(page);
        }
        all
    };
    assert_eq!(view_parts.len() as u64, view.parts);
    assert!(
        view_parts.iter().all(|p| p.sent.list.is_none()),
        "no part list yet"
    );

    let copy = ObjectStore::open(&out).unwrap();
    assert_eq!(copy.inner.index.layout().unwrap(), LAYOUT);
    assert_eq!(listed(&copy).await, want);
    assert_eq!(
        row(&copy, "bkt", "remote").segments,
        row(&s, "bkt", "remote").segments
    );
    let mut local = Vec::new();
    for (b, k, _) in &want {
        for seg in row(&copy, b, k).segments {
            let part = view_parts.iter().find(|p| p.segment == seg.id);
            if seg.remote.is_some() {
                assert!(part.is_none(), "remote {b}/{k} is no part");
                continue;
            }
            let part = part.unwrap_or_else(|| panic!("{b}/{k}: {} has a part", seg.id));
            assert_eq!(part.sent, sent_for(&seg));
            assert_eq!(part.sent.data_size, seg.size);
            local.push(seg.id);
        }
    }
    local.sort();
    let parts: Vec<_> = view_parts.iter().map(|p| p.segment.clone()).collect();
    assert_eq!(parts, local, "one part per named local segment, sorted");
    let sealed: u64 = view_parts.iter().map(|p| p.sent.sealed_size).sum();
    assert_eq!(sealed, view.named_bytes);

    assert_eq!(
        copy.backup_named().await.unwrap(),
        (view.named_bytes, view.named_files)
    );
    assert_backup_exact(&copy);
    assert_totals_exact(&copy);
    assert!(queued(&copy).await.is_empty());
    assert!(copy.next_to_move(None, 10).await.unwrap().is_empty());
    assert!(copy.list_multipart_uploads("bkt").await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// Each table of the copy is what `TABLE_FATES` says: a kept one row for row, an emptied
/// one empty, on a store with rows in every table.
#[tokio::test]
async fn every_table_of_the_copy_follows_its_decision() {
    let dir = root("view-fates");
    let (s, _remote) = populated(&dir).await;
    let (out, dst) = copy_root("view-fates-out");
    let view = s.backup_snapshot(&dst).await.unwrap();
    let live = s.inner.index.dump_tables().unwrap();
    let copy = ObjectStore::open(&out).unwrap();
    let copied = copy.inner.index.dump_tables().unwrap();
    let rows =
        |d: &[(String, Vec<String>)], t: &str| d.iter().find(|(n, _)| n == t).unwrap().1.clone();
    for (t, fate) in TABLE_FATES {
        let (src, dst) = (rows(&live, t), rows(&copied, t));
        match fate {
            Fate::Kept => {
                assert!(!src.is_empty(), "the fixture has {t} rows");
                assert_eq!(dst, src, "{t} kept");
            }
            Fate::Emptied => {
                assert!(!src.is_empty(), "the fixture has {t} rows");
                assert!(dst.is_empty(), "{t} emptied: {dst:?}");
            }
            Fate::Rebuilt => {}
        }
    }
    let names = |d: &Named| {
        d.iter()
            .map(|(b, k, _)| format!("{b}/{k}"))
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&listed(&copy).await), ["bkt/moved", "bkt/plain"]);
    assert_eq!(copy.index_seq().await.unwrap(), view.seq);
    assert_backup_exact(&copy);
    assert_totals_exact(&copy);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

/// Writes committed after the copy's read began — a newer version named, a named key
/// deleted, a swap, a new key sent — are all absent from it, and its numbers are those
/// from before them; the next copy has them.
#[tokio::test]
async fn a_write_racing_the_copy_stays_out() {
    let dir = root("view-race");
    let (s, remote, want) = mixed(&dir).await;
    let (named, seq) = (
        s.backup_named().await.unwrap(),
        s.index_seq().await.unwrap(),
    );
    let r = s.inner.index.begin_view().unwrap();
    assert_eq!(send(&s, "bkt", "over").await, MarkOutcome::Named);
    s.delete_object("bkt", "named").await.unwrap();
    assert_eq!(
        move_object(&s, &remote, "bkt", "slow").await,
        SwapOutcome::Swapped
    );
    put(&s, "bkt", "late", b"late").await;
    assert_eq!(send(&s, "bkt", "late").await, MarkOutcome::Named);
    assert_ne!(s.backup_named().await.unwrap(), named);

    let (out, dst) = copy_root("view-race-out");
    let view = s.inner.index.backup_snapshot_from(r, &dst).unwrap();
    assert_eq!(
        (view.seq, (view.named_bytes, view.named_files)),
        (seq, named)
    );
    assert_eq!(not_backed_up(&view), mixed_not_backed_up());
    let copy = ObjectStore::open(&out).unwrap();
    assert_eq!(listed(&copy).await, want);
    assert_backup_exact(&copy);
    drop(copy);

    let (out2, dst2) = copy_root("view-race-out2");
    let next = s.backup_snapshot(&dst2).await.unwrap();
    assert_eq!(next.seq, s.index_seq().await.unwrap());
    assert_eq!(
        (next.named_bytes, next.named_files),
        s.backup_named().await.unwrap()
    );
    let keys: Vec<_> = not_backed_up(&next).into_iter().map(|n| n.1).collect();
    assert_eq!(keys, ["demoted", "fresh", "half"]);
    let names: Vec<_> = listed(&ObjectStore::open(&out2).unwrap())
        .await
        .into_iter()
        .map(|(b, k, _)| format!("{b}/{k}"))
        .collect();
    assert_eq!(
        names,
        [
            "bk2/x",
            "bkt/demoted",
            "bkt/late",
            "bkt/mp",
            "bkt/over",
            "bkt/remote",
            "bkt/slow"
        ]
    );
    for d in [&dir, &out, &out2] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Counters that disagree with what the sent rows name refuse the copy, leaving no file:
/// a copy must never misstate what is off-host.
#[tokio::test]
async fn a_copy_is_refused_when_the_counters_disagree() {
    let dir = root("view-counters");
    let (s, _remote, _) = mixed(&dir).await;
    let (bytes, _) = s.backup_named().await.unwrap();
    s.inner.index.poke_named_bytes(bytes + 1).unwrap();
    let (out, dst) = copy_root("view-counters-out");
    let err = s.backup_snapshot(&dst).await.unwrap_err();
    assert!(err.to_string().contains("the counters say"), "{err}");
    assert!(!dst.exists());
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "temp removed");
    s.inner.index.poke_named_bytes(bytes).unwrap();
    s.backup_snapshot(&dst).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

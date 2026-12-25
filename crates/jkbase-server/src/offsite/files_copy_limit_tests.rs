//! What the copies and the files under them read of this server's disk is counted against the
//! read limit, each read by its size: one left out fails these. And when a first copy may go.

use super::super::files_send::tests::PROJECT;
use super::super::files_send::unreadable_tests::job;
use super::super::worker::now_unix;
use super::tests::{CopyRig, copy_rig};
use super::*;
use jkbase_objectstore::{BackupCopyReader, StorageClass};
use jkbase_pace::ReadLimit;

fn counted(limit: &ReadLimit, before: &mut u64) -> u64 {
    limit.taken() - std::mem::replace(before, limit.taken())
}

/// Bytes of the files (`o/`) the nightly bucket holds.
fn uploaded(c: &CopyRig) -> u64 {
    let s = c.r.s3.state();
    let files = s.objects.iter().filter(|(k, _)| k.starts_with("o/"));
    files
        .flat_map(|(_, versions)| versions)
        .map(|v| v.data.as_ref().map_or(0, |d| d.len() as u64))
        .sum()
}

async fn limited() -> (CopyRig, ReadLimit) {
    let mut c = copy_rig(false).await;
    let limit = ReadLimit::bytes_per_sec(1 << 40);
    c.r.sender = c.r.sender.with_read_limit(limit.clone());
    c.r.confirm_key();
    (c, limit)
}

/// A file: as it is sealed, then the sealed one for its hashes and as it goes out. One marked
/// unreadable is read once more, before anything is booked for it.
#[tokio::test]
async fn sending_files_is_counted() {
    let (mut c, limit) = limited().await;
    let mut before = 0;
    let body = vec![7u8; 100_000];
    c.r.put("a", &body, StorageClass::Standard).await;
    c.r.round().await;
    let sent = uploaded(&c);
    assert!(sent > 100_000);
    assert_eq!(counted(&limit, &mut before), 100_000 + 2 * sent);

    c.r.put("b", &body, StorageClass::Standard).await;
    let marked = job(&c.r.store, "b").await;
    let long_ago = Some(now_unix() - 7200);
    assert!(c.r.store.note_unreadable(&marked, long_ago).await.unwrap());
    c.r.round().await;
    let sent = uploaded(&c) - sent;
    assert!(sent > 100_000);
    assert_eq!(counted(&limit, &mut before), 2 * 100_000 + 2 * sent);
}

/// An index copy, step by step: the read ahead of its snapshot, the sort and what it sorted into,
/// then each list and the index as they are sent.
#[tokio::test]
async fn every_step_of_an_index_copy_is_counted() {
    let (mut c, limit) = limited().await;
    c.put_sent(&["a", "b", "c"]).await;
    let mut before = limit.taken();
    let mut state = CopyState::default();
    c.budget = Duration::ZERO;
    let index = c.r.store.index_len().await.unwrap();
    assert_eq!(c.turn(&mut state).await.unwrap(), Outcome::Paused);
    assert_eq!(counted(&limit, &mut before), index, "the snapshot");

    assert_eq!(c.turn(&mut state).await.unwrap(), Outcome::Paused);
    let (mut order, mut staged) = (None, None);
    for f in std::fs::read_dir(&c.work).unwrap() {
        let path = f.unwrap().path();
        let sorted = path.to_str().unwrap().ends_with(".order.redb");
        *(if sorted { &mut order } else { &mut staged }) = Some(path);
    }
    let (order, staged) = (order.unwrap(), staged.unwrap());
    let len = |p: &Path| std::fs::metadata(p).unwrap().len();
    let rows = BackupCopyReader::open(&staged).unwrap();
    let rows = rows.parts(None, 100).unwrap();
    assert_eq!(rows.len(), 3);
    let row = |r| serde_json::to_vec(r).unwrap().len() as u64;
    let sorted = rows.iter().map(row).sum::<u64>() + len(&order);
    assert_eq!(counted(&limit, &mut before), sorted, "the sort");

    let (staged, sent) = (len(&staged), uploaded(&c));
    let mut turns = 0;
    while c.turn(&mut state).await.unwrap() == Outcome::Paused {
        turns += 1;
        assert!(turns < 20);
    }
    assert_eq!(c.copies().len(), 1);
    let sent = uploaded(&c) - sent;
    assert_eq!(counted(&limit, &mut before), staged + 2 * sent, "the sends");
}

/// A project's first copy waits for a round of files begun since the project was noted, not for
/// ever, and only the first.
#[tokio::test]
async fn a_first_copy_waits_for_the_files() {
    let mut c = copy_rig(false).await;
    c.put_sent(&["a"]).await;
    let made = c.r.control.get_backup_item(&c.item()).unwrap().unwrap();
    let made = made.created_unix;
    let due = async |files_through, now| {
        let through = HashMap::from([(PROJECT.to_string(), files_through)]);
        let ctx = CopyCtx {
            files_through: Some(&through),
            ..c.ctx()
        };
        first_waits(ctx, &c.item(), now).unwrap()
    };
    assert!(due(made - 1, made).await);
    assert!(due(made - 1, made + FIRST_WAITS_SECS - 1).await);
    assert!(
        !due(made - 1, made + FIRST_WAITS_SECS).await,
        "not for ever"
    );
    assert!(due(made, made).await, "maybe begun before, that second");
    assert!(!due(made + 1, made).await, "the files had their turn");
    assert!(!due(0, made - 1).await, "a clock set back");

    let none = HashMap::from([("another".to_string(), u64::MAX)]);
    let ctx = CopyCtx {
        files_through: Some(&none),
        ..c.ctx()
    };
    let store = &c.r.store;
    assert_eq!(super::due(ctx, store, &c.item()).await.unwrap(), None);
    c.copy(CopySchedule::Nightly).await.unwrap();
    let day_ago = now_unix() - NIGHTLY_EVERY_SECS;
    assert!(day_ago > 0);
    assert!(!c.copies().is_empty());
    assert_eq!(super::due(ctx, store, &c.item()).await.unwrap(), None);
}

//! Since when a key waits to go off-host, and what reads that: the summary, the pages and the
//! overdue count. A wait is made older by writing its time into the row.

use super::backup::*;
use super::*;

const DAY: u64 = 24 * 60 * 60;

async fn store(tag: &str) -> (PathBuf, ObjectStore) {
    let dir = root(tag);
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    (dir, s)
}

async fn put(s: &ObjectStore, key: &str, body: &[u8]) {
    s.put_object("bkt", key, body, "text/plain", None)
        .await
        .unwrap();
}

/// Say that `key` has waited since `unix`.
fn wait_since(s: &ObjectStore, key: &str, unix: u64) {
    let at = format!("bkt/{key}");
    let set = |mut v: serde_json::Value| {
        assert!(v["waiting_unix"].is_u64(), "{at} doesn't wait");
        v["waiting_unix"] = unix.into();
        v
    };
    s.inner.index.poke_row("key_state", &at, set).unwrap();
}

/// Since when `key` waits by its row, queued or not.
fn since(s: &ObjectStore, key: &str) -> Option<u64> {
    let row = s
        .inner
        .index
        .peek_row("key_state", &format!("bkt/{key}"))
        .expect("a live key");
    row["waiting_unix"].as_u64()
}

/// Overwriting a file never makes its wait look shorter; a send of the live version ends it,
/// and the next write starts another. A deleted key's wait goes with it.
#[tokio::test]
async fn an_overwrite_keeps_the_wait_and_a_send_ends_it() {
    let (_dir, s) = store("wait-overwrite").await;
    let before = now_secs();
    put(&s, "hot", b"v0").await;
    let began = since(&s, "hot").unwrap();
    assert!((before..=now_secs()).contains(&began));
    let old = before - 5 * DAY;
    wait_since(&s, "hot", old);
    for i in 0..3 {
        put(&s, "hot", format!("version {i}").as_bytes()).await;
        let w = s.waiting_files().await.unwrap();
        assert_eq!((w.files, w.bytes, w.since_unix), (1, 9, Some(old)));
    }
    assert_eq!(send(&s, "bkt", "hot").await, MarkOutcome::Named);
    assert_eq!(since(&s, "hot"), None);
    assert_eq!(s.waiting_files().await.unwrap(), WaitingFiles::default());
    put(&s, "hot", b"after").await;
    assert!(since(&s, "hot").unwrap() >= before);
    assert_backup_exact(&s);

    wait_since(&s, "hot", old);
    s.delete_object("bkt", "hot").await.unwrap();
    assert_eq!(s.waiting_files().await.unwrap(), WaitingFiles::default());
    put(&s, "hot", b"another").await;
    assert!(since(&s, "hot").unwrap() >= before, "a new key");
    assert_backup_exact(&s);
}

/// A version sent while a newer one replaced it is off-host: the newer one waits from its own
/// time, not from when the sent one began to.
#[tokio::test]
async fn naming_an_overwritten_version_starts_the_wait_anew() {
    let (_dir, s) = store("wait-older").await;
    put(&s, "k", b"one").await;
    wait_since(&s, "k", 1_000);
    let j = job(&s, "bkt", "k").await;
    upload(&s, &j).await;
    put(&s, "k", b"two").await;
    assert_eq!(since(&s, "k"), Some(1_000), "nothing is named yet");
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Named);
    let live = s.head_object("bkt", "k").await.unwrap().last_modified;
    assert_eq!(since(&s, "k"), Some(live));
    assert_backup_exact(&s);

    // Written while the clock was ahead: it waits from now at the latest.
    let j = job(&s, "bkt", "k").await;
    upload(&s, &j).await;
    put(&s, "k", b"three").await;
    let ahead = |mut v: serde_json::Value| {
        v["last_modified"] = (now_secs() + DAY).into();
        v
    };
    s.inner.index.poke_row("objects", "bkt/k", ahead).unwrap();
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Named);
    assert!(since(&s, "k").unwrap() <= now_secs());
}

/// A wait dated while the clock was ahead is pulled back by the next change under the right
/// one; a change under a clock that is ahead can't push one later.
#[tokio::test]
async fn a_wait_dated_ahead_heals() {
    let (_dir, s) = store("wait-ahead").await;
    put(&s, "k", b"one").await;
    wait_since(&s, "k", now_secs() + 30 * DAY);
    put(&s, "k", b"two").await;
    assert!(since(&s, "k").unwrap() <= now_secs());
    assert_backup_exact(&s);
}

/// A slow-class version waiting for the mover is off-host nowhere either, so the wait goes on
/// through it though it is not queued; the move ends it.
#[tokio::test]
async fn a_slow_class_version_keeps_the_wait_until_it_moves() {
    let (_dir, s) = store("wait-slow").await;
    let remote = MemRemote::default();
    put(&s, "k", b"standard").await;
    wait_since(&s, "k", 1_000);
    put_class(&s, "bkt", "k", b"slow", StorageClass::StandardIa).await;
    assert_eq!(s.waiting_files().await.unwrap(), WaitingFiles::default());
    assert_eq!(since(&s, "k"), Some(1_000));
    assert_backup_exact(&s);
    put(&s, "k", b"standard again").await;
    let w = s.waiting_files().await.unwrap();
    assert_eq!((w.files, w.bytes, w.since_unix), (1, 14, Some(1_000)));

    put_class(&s, "bkt", "k", b"slow", StorageClass::StandardIa).await;
    move_object(&s, &remote, "bkt", "k").await;
    assert_eq!(since(&s, "k"), None);
    assert_backup_exact(&s);
}

/// A file the provider lost waits from when that was found out, unless it already waited.
#[tokio::test]
async fn a_lost_file_waits_from_when_it_was_missed() {
    let (_dir, s) = store("wait-lost").await;
    let before = now_secs();
    let lose = async |k: &str| {
        let row = s.inner.index.peek_row("backup_sent", &format!("bkt/{k}"));
        let seg = row.unwrap()["manifest"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        let file = format!("f-{seg}");
        assert_eq!(s.lost_parts(&[(seg, file)]).await.unwrap(), 1);
    };
    for k in ["sent", "over"] {
        put(&s, k, b"body").await;
        send(&s, "bkt", k).await;
    }
    put(&s, "over", b"newer body").await;
    wait_since(&s, "over", 1_000);
    lose("sent").await;
    lose("over").await;
    assert!(since(&s, "sent").unwrap() >= before);
    assert_eq!(since(&s, "over"), Some(1_000));
    let w = s.waiting_files().await.unwrap();
    assert_eq!((w.files, w.bytes, w.since_unix), (2, 14, Some(1_000)));
    assert_backup_exact(&s);
}

/// Pages list every waiting file once, in the order they are sent, whatever is overwritten or
/// sent between them; a cursor nobody was given is refused.
#[tokio::test]
async fn pages_list_every_waiting_file_once() {
    let (_dir, s) = store("wait-pages").await;
    assert_eq!(
        s.waiting_page(None, 2).await.unwrap(),
        WaitingPage::default()
    );
    let long = key_of(1024, "long");
    for k in ["b", "a", "d", &long] {
        put(&s, k, b"x").await;
    }
    put(&s, "sent", b"x").await;
    send(&s, "bkt", "sent").await;
    put(&s, "sent", b"newer").await;
    put_class(&s, "bkt", "slow", b"cold", StorageClass::StandardIa).await;

    let first = s.waiting_page(None, 2).await.unwrap();
    // Listed already: neither an overwrite nor a send of it brings it back.
    put(&s, "a", b"xx").await;
    send(&s, "bkt", "b").await;
    let second = s.waiting_page(first.next.as_deref(), 2).await.unwrap();
    let third = s.waiting_page(second.next.as_deref(), 2).await.unwrap();
    assert_eq!(third.next, None);
    let all: Vec<_> = [&first, &second, &third]
        .iter()
        .flat_map(|p| &p.files)
        .map(|f| (f.key.as_str(), f.bytes, f.older_sent))
        .collect();
    let want = [
        ("b", 1, false),
        ("a", 1, false),
        ("d", 1, false),
        (long.as_str(), 1, false),
        ("sent", 5, true),
    ];
    assert_eq!(all, want);
    assert!(first.files.iter().all(|f| f.since_unix.is_some()));
    // The last page exactly full: nothing after it, so no cursor.
    assert_eq!(s.waiting_page(None, 4).await.unwrap().next, None);
    let past_long = second.next.unwrap();
    assert!(s.waiting_page(Some(&past_long), 2).await.is_ok());

    let too_long = "30".repeat(5_000);
    for bad in ["", "zz", "0", "é", "00", &"30".repeat(21), &too_long] {
        let e = s.waiting_page(Some(bad), 2).await.unwrap_err();
        assert!(
            matches!(e, ObjectError::InvalidArgument(_)),
            "{bad:.40}: {e}"
        );
    }
}

/// The overdue count takes what its caller calls overdue, a file with no time among it, and
/// says so when it didn't look at them all.
#[tokio::test]
async fn overdue_files_are_counted_up_to_a_limit() {
    let (_dir, s) = store("wait-overdue").await;
    for k in ["a", "b", "c", "d"] {
        put(&s, k, k.repeat(3).as_bytes()).await;
    }
    wait_since(&s, "b", 700);
    wait_since(&s, "c", 500);
    let old = |t: Option<u64>| t.is_none_or(|t| t < 1_000);
    let got = s.overdue_files(old, 4).await.unwrap();
    let want = OverdueFiles {
        files: 2,
        bytes: 6,
        since_unix: Some(500),
        all_read: true,
        unreadable: 0,
        altered: 0,
    };
    assert_eq!(got, want);
    let got = s.overdue_files(old, 2).await.unwrap();
    assert_eq!((got.files, got.since_unix), (1, Some(700)));
    assert!(!got.all_read);
}

/// The first open of a layout-4 index dates from then, once, every key off-host nowhere: the
/// queued ones and the slow-class ones the mover hasn't taken, but not one already sent. What
/// waited before is unknown, and a restart doesn't start the wait again.
#[tokio::test]
async fn opening_a_layout_4_index_dates_what_is_queued() {
    let (dir, s) = store("wait-layout").await;
    for k in ["a", "b", "sent"] {
        put(&s, k, k.as_bytes()).await;
    }
    send(&s, "bkt", "sent").await;
    for (k, body) in [
        ("slow", &b"cold"[..]),
        ("slow-empty", b""),
        ("slow-sent", b""),
    ] {
        put_class(&s, "bkt", k, body, StorageClass::StandardIa).await;
    }
    send(&s, "bkt", "slow-sent").await;
    let places = s.inner.index.backup_recount().unwrap().1.queue;
    s.inner.index.forget_waits().unwrap();
    drop(s);

    let before = now_secs();
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.inner.index.layout().unwrap(), crate::index::LAYOUT);
    assert_backup_exact(&s);
    assert_eq!(s.inner.index.backup_recount().unwrap().1.queue, places);
    let w = s.waiting_files().await.unwrap();
    assert_eq!((w.files, w.bytes), (3, 2), "a, b and slow-empty");
    assert!(w.since_unix.unwrap() >= before);
    assert!(since(&s, "slow").unwrap() >= before);
    assert_eq!((since(&s, "sent"), since(&s, "slow-sent")), (None, None));

    wait_since(&s, "a", 1_000);
    drop(s);
    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.waiting_files().await.unwrap().since_unix, Some(1_000));
}

/// The first open of a layout-5 index stamps it and moves nothing: what waited keeps its place
/// and since when. A server from before unreadable files were marked refuses it from then on.
#[tokio::test]
async fn opening_a_layout_5_index_only_stamps_it() {
    use crate::index::{LAYOUT, LAYOUT_V5};
    let (dir, s) = store("wait-layout-5").await;
    for k in ["a", "b"] {
        put(&s, k, k.as_bytes()).await;
    }
    wait_since(&s, "a", 1_000);
    let before = s.waiting_files().await.unwrap();
    assert_eq!((before.files, before.since_unix), (2, Some(1_000)));
    let places = s.inner.index.backup_recount().unwrap().1.queue;
    s.inner.index.set_layout(LAYOUT_V5).unwrap();
    drop(s);
    let s = ObjectStore::open(&dir).unwrap();
    let stamp = s.inner.index.layout().unwrap();
    assert!(stamp == LAYOUT && stamp > LAYOUT_V5);
    assert_eq!(s.waiting_files().await.unwrap(), before);
    assert_eq!(s.inner.index.backup_recount().unwrap().1.queue, places);
    assert_backup_exact(&s);
}

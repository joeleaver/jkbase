//! What a file costs in commits, and a crash at each of them: the server dies just before a commit,
//! any of either store's, so what is durable is what the ones before it left. Then both stores are
//! reopened and the next round goes on.

use super::tests::{PROJECT, Rig, TENANT, rig};
use super::*;
use crate::offsite::files_round::files_round;
use crate::slow_remote::keys::MoverKeys;
use jkbase_control::store::{BackupUsage, Usage};
use jkbase_objectstore::StorageClass;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

/// The commits each store made.
#[derive(Default)]
struct Commits {
    index: AtomicU64,
    ledger: AtomicU64,
}

impl Commits {
    fn both(&self) -> (u64, u64) {
        (self.index.load(SeqCst), self.ledger.load(SeqCst))
    }
}

/// Count the commits of `r`'s stores, and let them die after `allowed`. If `cut_puts`, the provider
/// gets nothing after the last of those either: an upload then begun never arrives.
fn count(r: &Rig, allowed: u64, cut_puts: bool) -> Arc<Commits> {
    let made = Arc::new(Commits::default());
    let hook = |of: fn(&Commits) -> &AtomicU64| {
        let (made, s3) = (made.clone(), r.s3.state.clone());
        move || {
            // One commit at a time: the sender waits for each.
            let (index, ledger) = made.both();
            if index + ledger >= allowed {
                return false;
            }
            if index + ledger + 1 == allowed && cut_puts {
                s3.lock().unwrap().refuse_puts = true;
            }
            of(&made).fetch_add(1, SeqCst);
            true
        }
    };
    r.store.set_commit_hook(hook(|m| &m.index));
    r.control.set_commit_hook(hook(|m| &m.ledger));
    made
}

/// A round that may fail, as one the server dies in does.
async fn try_round(r: &mut Rig) {
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        file_charge: 0,
        limits: SendLimits::default(),
    };
    let _ = files_round(ctx, MoverKeys::of(&r.keys), &r.svc, &mut r.state).await;
}

/// The server started again: both stores opened afresh, and nothing kept in memory.
fn restart(r: Rig) -> Rig {
    let data = r.data_dir();
    let Rig {
        _dir,
        control,
        gates,
        svc,
        s3,
        sender,
        keys,
        store,
        state,
    } = r;
    drop((control, svc, store, state));
    let path = _dir.path().join("ctl.redb");
    let mut tries = 0;
    let control = loop {
        // The last handle's file lock goes a moment after it.
        match Store::open(&path) {
            Ok(s) => break s,
            Err(e) if tries == 100 => panic!("{e:#}"),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
        tries += 1;
    };
    s3.state().refuse_puts = false;
    let svc = ObjectStoreService::new(
        data.clone(),
        control.clone(),
        "storage.test".into(),
        gates.clone(),
    );
    let store = ObjectStore::open(data.join("objectstore").join(PROJECT)).unwrap();
    Rig {
        _dir,
        control,
        gates,
        svc: Arc::new(svc),
        s3,
        sender,
        keys,
        store: Arc::new(store),
        state: FilesState::default(),
    }
}

/// Small files, an empty one, and one sent before and overwritten since.
async fn small_files() -> Rig {
    let mut r = rig().await;
    r.confirm_key();
    r.put("again", b"first", StorageClass::Standard).await;
    r.round().await;
    r.put("a", b"alpha", StorageClass::Standard).await;
    r.put("again", b"second", StorageClass::Standard).await;
    r.put("empty", b"", StorageClass::Standard).await;
    r.put("z", &[7; 70_000], StorageClass::Standard).await;
    r
}

/// One file of two segments.
async fn two_segments() -> Rig {
    let r = rig().await;
    r.confirm_key();
    let up = r.store.create_multipart("bkt", "big", "text/plain", None);
    let up = up.await.unwrap();
    for (n, body) in [(1, &vec![1u8; 5 << 20][..]), (2, b"tail")] {
        let part = r.store.upload_part("bkt", &up, n, body, None);
        part.await.unwrap();
    }
    let done = r.store.complete_multipart("bkt", "big", &up, &[1, 2]);
    done.await.unwrap();
    r
}

/// What the provider holds: name and size.
fn held(r: &Rig) -> Vec<(String, u64)> {
    let s = r.s3.state();
    let size = |v: &crate::slow_remote::tests::fake_s3::FakeVersion| {
        let data = v.data.as_ref().expect("no delete markers");
        data.len() as u64
    };
    s.objects
        .iter()
        .flat_map(|(name, vs)| vs.iter().map(move |v| (name.clone(), size(v))))
        .collect()
}

fn sum<'a>(files: impl Iterator<Item = &'a (String, u64)>) -> Usage {
    files.fold(Usage::default(), |u, (_, bytes)| {
        u.plus(Usage {
            bytes: *bytes,
            files: 1,
        })
    })
}

/// Every file the index names is at the provider, as it says, and nothing is there twice.
async fn assert_held(r: &Rig, at: &str) {
    for p in r.view().await {
        let mut s = r.s3.state();
        let v = s.only_version(&format!("o/{}", p.sent.file_id));
        assert_eq!(v.id, p.sent.version_id, "{at}");
        let len = v.data.as_ref().unwrap().len() as u64;
        assert_eq!(len, p.sent.sealed_size, "{at}");
    }
}

/// Crash `files`' round at every commit there is, with an upload under way then having arrived
/// and not, and check what the next start's round makes of it against a round nothing cut.
/// Returns the commits a whole round makes.
fn crash_everywhere(files: AsyncRig) -> u64 {
    let (all, versions, want) = on_a_runtime(async {
        let mut clean = files().await;
        let made = count(&clean, u64::MAX, false);
        clean.round().await;
        clean.assert_settled().await;
        assert_held(&clean, "clean").await;
        let (index, ledger) = made.both();
        (index + ledger, clean.versions(), clean.usage())
    });
    // Side by side: each has stores of its own, and there are many.
    let next = AtomicU64::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                loop {
                    let case = next.fetch_add(1, SeqCst);
                    if case >= 2 * all {
                        break;
                    }
                    let (n, arrives) = (case / 2, case.is_multiple_of(2));
                    let at = format!("dead after commit {n} of {all}, upload arrives: {arrives}");
                    let left = on_a_runtime(crash_at(files, n, arrives, &at));
                    assert_eq!(left.versions, versions, "{at}: sent twice or not");
                    let u = left.usage;
                    let have = (u.named, u.reserved);
                    assert_eq!(have, (want.named, want.reserved), "{at}");
                    // A cut file is counted in the tail before anything is sent (P0-LED-2), so
                    // twice until its lock ends. That and no more.
                    assert_eq!(u.tail, want.tail.plus(left.cut), "{at}");
                }
            });
        }
    });
    all
}

/// The round after a crash at commit `n`; returns what it left.
async fn crash_at(files: AsyncRig, n: u64, arrives: bool, at: &str) -> Left {
    let mut r = files().await;
    let before: BTreeSet<_> = held(&r).into_iter().collect();
    let made = count(&r, n, !arrives);
    try_round(&mut r).await;
    let (index, ledger) = made.both();
    assert_eq!(index + ledger, n, "{at}");

    // P0-LED-1, at the instant of the crash: whatever is locked off-host is counted. In bytes,
    // as a booking and a name count a version of many files as one; no sealed file has none.
    let (u, off_host) = (r.usage(), held(&r));
    let counted = u.named.plus(u.tail).plus(u.reserved);
    let locked = sum(off_host.iter());
    assert!(
        counted.bytes >= locked.bytes,
        "{at}: {locked:?} locked, {counted:?} counted"
    );

    let mut r = restart(r);
    assert_held(&r, at).await;
    let named: BTreeSet<_> = r.parts().await.into_iter().map(|(_, f)| f).collect();
    r.round().await;
    assert_held(&r, at).await;
    r.assert_settled().await;
    let left = r.store.next_backup_batch(10).await.unwrap();
    assert!(left.is_empty(), "{at}");
    let cut = off_host.iter().filter(|f| {
        let id = f.0.strip_prefix("o/").unwrap();
        !before.contains(*f) && !named.contains(id)
    });
    Left {
        versions: r.versions(),
        usage: r.usage(),
        cut: sum(cut),
    }
}

/// What a crash's next round left.
struct Left {
    /// At the provider.
    versions: usize,
    usage: BackupUsage,
    /// Files that had arrived and weren't named when the server died.
    cut: Usage,
}

fn on_a_runtime<T>(f: impl Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    rt.unwrap().block_on(f)
}

type AsyncRig = fn() -> std::pin::Pin<Box<dyn Future<Output = Rig>>>;

#[test]
fn a_crash_at_any_commit_of_small_files_loses_and_repeats_nothing() {
    let all = crash_everywhere(|| Box::pin(small_files()));
    // The pass's first named total, four a file, and two for the version one of them replaced.
    assert_eq!(all, 1 + 4 * 4 + 2);
}

#[test]
fn a_crash_at_any_commit_of_a_file_of_several_segments_loses_and_repeats_nothing() {
    let all = crash_everywhere(|| Box::pin(two_segments()));
    // The start's reset and sweep, the first named total, four for a file and two more for its
    // second segment.
    assert_eq!(all, 3 + 4 + 2);
}

/// Each commit is a flush to disk, of which there are few to be had: a file of one segment makes
/// two in each store, and no more however many there are.
#[tokio::test]
async fn a_small_file_costs_four_commits() {
    let mut made = Vec::new();
    for files in [2, 7] {
        let mut r = rig().await;
        r.confirm_key();
        for i in 0..files {
            r.put(&format!("k{i}"), b"small", StorageClass::Standard)
                .await;
        }
        let commits = count(&r, u64::MAX, false);
        r.round().await;
        assert_eq!(r.usage().named.files, files);
        made.push(commits.both());
    }
    let each = (made[1].0 - made[0].0, made[1].1 - made[0].1);
    assert_eq!(each, (2 * 5, 2 * 5), "index, ledger");
}

/// A version named as its project was deleted: the ledger hears of it after the tombstone is there.
/// Settled then it is in the tail, once however often, and its booking is given back.
#[tokio::test]
async fn a_version_settled_after_its_project_was_deleted_is_counted_once() {
    let mut r = rig().await;
    r.confirm_key();
    r.put("a", b"alpha", StorageClass::Standard).await;
    // Dead before the last commit: named, not settled.
    let made = count(&r, 3 + 3, false);
    try_round(&mut r).await;
    assert_eq!(made.both(), (3, 3));
    let (bytes, files) = r.store.backup_named().await.unwrap();
    let (named, inc) = (Usage { bytes, files }, r.inc());
    let r = restart(r);
    let booked = r.usage().reserved;
    assert_eq!(booked, named, "a booking the start hasn't dropped yet");
    r.control.tombstone_project(PROJECT).unwrap().unwrap();
    let owner = LedgerOwner::Tenant(TENANT);
    for _ in 0..2 {
        let settled = r.control.settle_backup_send(
            (PROJECT, &inc.generation),
            Some(named),
            owner,
            booked,
            now_unix(),
        );
        assert!(settled.unwrap().is_some());
        let u = r.usage();
        assert_eq!((u.named, u.tail), (Usage::default(), named));
        assert_eq!(u.reserved, Usage::default());
    }
}

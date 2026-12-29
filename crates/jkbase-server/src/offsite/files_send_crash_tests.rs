//! What a file costs in commits, and a crash at each of them: the server dies just before a commit,
//! any of either store's, so what is durable is what the ones before it left. Then both stores are
//! reopened and the next round goes on.

use super::tests::{PROJECT, Rig, TENANT, rig};
use super::*;
use crate::offsite::files_round::files_round;
use crate::slow_remote::keys::MoverKeys;
use jkbase_control::store::{BackupUsage, LedgerOwner, Usage};
use jkbase_objectstore::StorageClass;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

/// The commits each store made.
#[derive(Default)]
pub(in crate::offsite) struct Commits {
    index: AtomicU64,
    ledger: AtomicU64,
    /// Uploads the provider had been sent as each was made.
    puts: Mutex<Vec<usize>>,
}

impl Commits {
    pub(in crate::offsite) fn both(&self) -> (u64, u64) {
        (self.index.load(SeqCst), self.ledger.load(SeqCst))
    }
}

/// Count the commits of `r`'s stores, and let them die after `allowed`. After the last of those the
/// provider gets no more than `arrive` uploads either: any other then begun never arrives.
pub(in crate::offsite) fn count(r: &Rig, allowed: u64, arrive: usize) -> Arc<Commits> {
    let made = Arc::new(Commits::default());
    let hook = |of: fn(&Commits) -> &AtomicU64| {
        let (made, s3) = (made.clone(), r.s3.state.clone());
        move || {
            // One commit at a time: the sender waits for each.
            let (index, ledger) = made.both();
            if index + ledger >= allowed {
                return false;
            }
            if index + ledger + 1 == allowed && arrive < usize::MAX {
                let mut s3 = s3.lock().unwrap();
                s3.puts_allowed = s3.puts + arrive;
                s3.refuse_puts_after = true;
            }
            made.puts.lock().unwrap().push(s3.lock().unwrap().puts);
            of(&made).fetch_add(1, SeqCst);
            true
        }
    };
    r.store.set_commit_hook(hook(|m| &m.index));
    r.control.set_commit_hook(hook(|m| &m.ledger));
    made
}

/// A round that may fail, as one the server dies in does.
pub(in crate::offsite) async fn try_round(r: &mut Rig) {
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        file_charge: 0,
        limits: SendLimits::default(),
    };
    let _ = files_round(ctx, MoverKeys::of(&r.keys), &r.svc, &mut r.state).await;
}

/// The server started again: both stores opened afresh, and nothing kept in memory.
pub(in crate::offsite) fn restart(r: Rig) -> Rig {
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
    s3.state().refuse_puts_after = false;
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
pub(in crate::offsite) async fn two_segments() -> Rig {
    let r = rig().await;
    r.confirm_key();
    put_two_segments(&r).await;
    r
}

/// `big`, of 5 MiB and a tail.
pub(in crate::offsite) async fn put_two_segments(r: &Rig) {
    let up = r.store.create_multipart("bkt", "big", "text/plain", None);
    let up = up.await.unwrap();
    for (n, body) in [(1, &vec![1u8; 5 << 20][..]), (2, b"tail")] {
        let part = r.store.upload_part("bkt", &up, n, body, None);
        part.await.unwrap();
    }
    let done = r.store.complete_multipart("bkt", "big", &up, &[1, 2]);
    done.await.unwrap();
}

/// What the provider holds: name and size.
pub(in crate::offsite) fn held(r: &Rig) -> Vec<(String, u64)> {
    let s = r.s3.state();
    let size = |v: &crate::slow_remote::fake_s3::FakeVersion| {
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
pub(in crate::offsite) async fn assert_held(r: &Rig, at: &str) {
    for p in r.view().await {
        let mut s = r.s3.state();
        let v = s.only_version(&format!("o/{}", p.sent.file_id));
        assert_eq!(v.id, p.sent.version_id, "{at}");
        let len = v.data.as_ref().unwrap().len() as u64;
        assert_eq!(len, p.sent.sealed_size, "{at}");
    }
}

/// Crash `files`' round at every commit there is, each with none, one, and so on to all of the
/// uploads that follow it having arrived, which is a crash between any two of them, and check what
/// the next start's round makes of it against a round nothing cut. Returns the commits a whole round
/// makes.
pub(in crate::offsite) fn crash_everywhere(files: AsyncRig) -> u64 {
    let (cases, versions, want) = on_a_runtime(async {
        let mut clean = files().await;
        let mut before = clean.s3.state().puts;
        let made = count(&clean, u64::MAX, usize::MAX);
        clean.round().await;
        clean.assert_settled().await;
        assert_held(&clean, "clean").await;
        let mut cases = Vec::new();
        for (n, puts) in made.puts.lock().unwrap().iter().enumerate() {
            cases.extend((0..=puts - before).map(|arrives| (n as u64, arrives)));
            before = *puts;
        }
        (cases, clean.versions(), clean.usage())
    });
    let all = cases.last().unwrap().0 + 1;
    // Side by side: each has stores of its own, and there are many.
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                while let Some(&(n, arrives)) = cases.get(next.fetch_add(1, SeqCst)) {
                    let at = format!("dead after commit {n} of {all}, uploads arrived: {arrives}");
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
async fn crash_at(files: AsyncRig, n: u64, arrives: usize, at: &str) -> Left {
    let mut r = files().await;
    let before: BTreeSet<_> = held(&r).into_iter().collect();
    let made = count(&r, n, arrives);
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

pub(in crate::offsite) fn on_a_runtime<T>(f: impl Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    rt.unwrap().block_on(f)
}

pub(in crate::offsite) type AsyncRig = fn() -> std::pin::Pin<Box<dyn Future<Output = Rig>>>;

#[test]
fn a_crash_at_any_commit_of_small_files_loses_and_repeats_nothing() {
    let all = crash_everywhere(|| Box::pin(small_files()));
    // The pass's first named total, four for all of them together, and two for the version one of
    // them replaced.
    assert_eq!(all, 1 + 4 + 2);
}

#[test]
fn a_crash_at_any_commit_of_a_file_of_several_segments_loses_and_repeats_nothing() {
    let all = crash_everywhere(|| Box::pin(two_segments()));
    // The start's reset and sweep, the first named total, four for a file and two more for its
    // second segment.
    assert_eq!(all, 3 + 4 + 2);
}

/// Each commit is a flush to disk, of which there are few to be had: files sent together make two
/// in each store, and one sent alone, here as a turn's only one, as many.
#[tokio::test]
async fn files_sent_together_cost_four_commits() {
    let mut made = Vec::new();
    for (files, turn) in [(16, 1_000), (16 * 6, 1_000), (6, 1)] {
        let mut r = rig().await;
        r.confirm_key();
        for i in 0..files {
            r.put(&format!("k{i}"), b"small", StorageClass::Standard)
                .await;
        }
        let commits = count(&r, u64::MAX, usize::MAX);
        let limits = SendLimits {
            versions: turn,
            ..SendLimits::default()
        };
        r.round_with(limits).await;
        assert_eq!(r.usage().named.files, files);
        made.push(commits.both());
    }
    // Besides: the start's reset, sweep and first named total.
    let (index, ledger) = made[0];
    assert_eq!(made[1], (index + 2 * 5, ledger + 2 * 5), "index, ledger");
    // And each of the other turns' own named total.
    assert_eq!(
        made[2],
        (made[1].0, made[1].1 + 5),
        "a file alone costs what 16 do"
    );
}

/// A version named as its project was deleted: the ledger hears of it after the tombstone is there.
/// Settled then it is in the tail, once however often, and its booking is given back.
#[tokio::test]
async fn a_version_settled_after_its_project_was_deleted_is_counted_once() {
    let mut r = rig().await;
    r.confirm_key();
    r.put("a", b"alpha", StorageClass::Standard).await;
    // Dead before the last commit: named, not settled.
    let made = count(&r, 3 + 3, usize::MAX);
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

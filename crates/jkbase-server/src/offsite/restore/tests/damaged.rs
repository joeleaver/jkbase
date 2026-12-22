//! A live index damaged past reading, which is often why there is a restore. redb panics on many
//! such files instead of erring.

use super::*;
use jkbase_seal::sealed_len;

type Harm = fn(&mut Vec<u8>);

const HARMS: [(&str, Harm); 4] = [
    ("half", |b| b.truncate(b.len() / 2)),
    ("zeros", |b| b.fill(0)),
    ("ones", |b| b.fill(0xff)),
    ("empty", |b| b.clear()),
];

fn harm(root: &Path, how: Harm) {
    let path = ObjectStore::index_path(root);
    let mut bytes = std::fs::read(&path).unwrap();
    how(&mut bytes);
    std::fs::write(&path, bytes).unwrap();
}

/// A store with a copy to go back to, files sent since, and a segment nothing says was sent:
/// what a crash in the middle of a send leaves once a start has dropped its booking. Last, the
/// bytes that may be locked for it: the ledger's tail must reach that by itself, as what the
/// restored store names says nothing of them.
async fn since() -> (Down, BackupCopy, Contents, u64) {
    let mut u = up().await;
    u.put_sent(&["a", "b"]).await;
    let copy = u.copy(CopySchedule::Nightly).await;
    let want = contents(&u.root()).await;
    u.put_sent(&["c", "d"]).await;
    let in_flight = b"cut off in the middle of its send";
    u.r.put("e", in_flight, StorageClass::Standard).await;
    let d = u.stop();
    let locked = d.usage().used().bytes + sealed_len(in_flight.len() as u64).unwrap();
    (d, copy, want, locked)
}

#[tokio::test]
async fn a_restore_over_a_damaged_index_finishes_and_counts_all_that_is_locked() {
    for (what, how) in HARMS {
        let (d, copy, want, locked) = since().await;
        harm(&d.live(), how);
        let r = d.restored(&d.host(), &copy).await;
        assert!(r.replaced.unwrap().exists());
        assert_eq!(contents(&d.live()).await, want, "{what}");
        assert!(!d.marker().exists(), "{what}");
        d.assert_named_total().await;
        let used = d.usage().tail;
        assert!(
            used.bytes >= locked && used.files >= 5,
            "{what}: {used:?} {locked}"
        );
    }
}

#[tokio::test]
async fn a_rerun_over_a_damaged_index_finishes_and_counts_it_once() {
    for (what, how) in HARMS {
        let mut counted = Vec::new();
        for at in [Step::Marked, Step::Exchanged, Step::Counted, Step::Settled] {
            let (d, copy, want, locked) = since().await;
            harm(&d.live(), how);
            crash(&d, &copy, at).await;
            if at == Step::Exchanged {
                // The server ran meanwhile, and says what the restored store names.
                let store = ObjectStore::open(d.live()).unwrap();
                let (bytes, files) = store.backup_named().await.unwrap();
                let generation = d.control.project_generation(PROJECT).unwrap().unwrap();
                d.control
                    .set_backup_named(PROJECT, &generation, bytes, files)
                    .unwrap();
            }
            d.run(&d.host(), request(&copy)).await.unwrap();
            assert_eq!(contents(&d.live()).await, want, "{what} {at:?}");
            assert!(!d.marker().exists(), "{what} {at:?}");
            d.assert_named_total().await;
            let used = d.usage().tail;
            assert!(used.bytes >= locked, "{what} {at:?}: {used:?} {locked}");
            counted.push(used);
        }
        assert!(
            counted.iter().all(|u| *u == counted[0]),
            "{what}: {counted:?}"
        );
    }
}

/// No index at all says no more than a damaged one.
#[tokio::test]
async fn files_of_a_lost_store_stay_counted() {
    let (d, copy, _, _) = since().await;
    let before = d.usage().used();
    std::fs::remove_dir_all(d.live()).unwrap();
    d.restored(&d.host(), &copy).await;
    let after = d.usage().used();
    assert!(after.bytes >= before.bytes && after.files >= before.files);
    d.assert_named_total().await;
}

/// The restored store is live and then breaks: finishing says so, and there is a way on. The
/// replaced index can still be read, so its files are counted one by one: all but "e", which no
/// journal says was ever sent.
#[tokio::test]
async fn a_restored_store_that_breaks_before_the_end_can_be_restored_again() {
    for (what, how) in HARMS {
        let (d, copy, want, _) = since().await;
        let locked = d.usage().used();
        crash(&d, &copy, Step::Exchanged).await;
        harm(&d.live(), how);
        let e = d.run(&d.host(), request(&copy)).await.unwrap_err();
        assert!(e.to_string().contains("--abandon"), "{what}: {e:#}");
        let a = super::super::abandon::abandon(&d.control, &d.data, PROJECT, now_unix());
        assert!(a.await.unwrap().exchanged);
        assert_eq!(d.usage().tail, locked, "{what}");
        d.restored(&d.host(), &copy).await;
        assert_eq!(contents(&d.live()).await, want, "{what}");
    }
}

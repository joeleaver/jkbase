//! One tenant's many projects against everyone else's files: whose turn it is to send, and
//! what a turn may do. With no time for a second turn, rounds count turns; where a round has
//! several, an upload held till the round's time is up shows how far it got. The rig is
//! `files_send_tests`'.

use super::*;
use crate::offsite::files_ledger::tests::three_segments;
use crate::offsite::files_send::SendLimits;
use crate::offsite::files_send::tests::{PROJECT, Rig, TENANT, rig, with_held_put};
use jkbase_objectstore::StorageClass;
use jkbase_seal::ObjectId;
use std::path::Path;
use std::time::Duration;

/// Sorts before the rig's tenant, as `a…` does before its project: it is served first, the
/// worst case for the rest.
const HOSTILE: &str = "a-hostile";

/// A turn of `versions`, and one of them a round.
fn one_turn_a_round(versions: u64) -> SendLimits {
    SendLimits {
        versions,
        round: Duration::ZERO,
        ..SendLimits::default()
    }
}

/// Project `id` of `tenant` with `files` versions waiting.
async fn waiting(r: &Rig, id: &str, tenant: &str, files: usize) {
    let store = r.project(id, tenant).await;
    for i in 0..files {
        let key = format!("k{i}");
        store
            .put_object_with("bkt", &key, id.as_bytes(), Default::default())
            .await
            .unwrap();
    }
    drop(store);
    mint_key(r, id);
}

fn mint_key(r: &Rig, id: &str) {
    let generation = r.control.project_generation(id).unwrap().unwrap();
    r.control
        .ensure_project_data_key(id, &generation, &r.keys.host_key, &r.keys.recovery)
        .unwrap();
}

/// Project `id` of `tenant` with `like`'s object store as it is: made file by file, hundreds of
/// them take a minute.
fn waiting_like(r: &Rig, id: &str, tenant: &str, like: &str) {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let to = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                copy(&e.path(), &to);
            } else {
                std::fs::copy(e.path(), to).unwrap();
            }
        }
    }
    r.add_project(id, tenant);
    let roots = r.data_dir().join("objectstore");
    copy(&roots.join(like), &roots.join(id));
    mint_key(r, id);
}

fn confirm_keys(r: &Rig) {
    let pending = r.control.pending_project_data_keys().unwrap();
    r.control.confirm_project_data_keys(&pending).unwrap();
}

/// Versions `id` still has to send.
async fn left(r: &Rig, id: &str) -> usize {
    let store = r.svc.pass_store(id).await.unwrap().unwrap();
    let n = store.next_backup_batch(1_000).await.unwrap().len();
    r.svc.close_store(store).await;
    n
}

/// Rounds, a turn each and a version a turn, until the rig's project has sent its one file,
/// behind `own` more projects of its owner's. Beside it, `owners` hostile tenants with files
/// always waiting, the first with `more` further projects.
async fn rounds_beside(owners: usize, more: usize, own: usize) -> usize {
    let mut r = rig().await;
    r.put("a", b"alpha", StorageClass::Standard).await;
    r.confirm_key();
    for i in 0..own {
        waiting(&r, &format!("own{i}"), TENANT, 2).await;
    }
    for o in 0..owners {
        let tenant = format!("{HOSTILE}{o}");
        // Enough to keep its owner busy till the end.
        waiting(&r, &format!("a{o}-first"), &tenant, 5).await;
    }
    for i in 0..more {
        let id = format!("a0-{i:03}");
        waiting_like(&r, &id, &format!("{HOSTILE}0"), "a0-first");
    }
    confirm_keys(&r);
    for round in 1..=300 {
        r.round_with(one_turn_a_round(1)).await;
        if left(&r, PROJECT).await == 0 {
            return round;
        }
    }
    panic!("never sent");
}

/// Files wait for one turn of each other owner's for each of their own owner's, as the module
/// docs bound it, however many projects the others have.
#[tokio::test]
async fn others_projects_do_not_delay_a_file() {
    for (owners, own, more) in [(1, 0, &[5][..]), (3, 2, &[5, 200])] {
        let fewest = rounds_beside(owners, 0, own).await;
        // A round is a turn, so `R` is one for each owner, this one included.
        let bound = (owners + 1) * (1 + 2 * own);
        assert!(fewest <= bound, "{owners} owners, {own} own: {fewest}");
        for &more in more {
            let rounds = rounds_beside(owners, more, own).await;
            assert_eq!(rounds, fewest, "{owners} owners, {more} more, {own} own");
        }
    }
}

/// A turn's limits are its owner's, not each project's: the versions it may send are shared
/// among as many projects as fit. The one cut off goes first in the next turn, with a whole one.
#[tokio::test]
async fn an_owners_projects_share_its_turn() {
    let mut r = rig().await;
    r.control.tombstone_project(PROJECT).unwrap().unwrap(); // out of the way
    for (id, files) in [("a1", 2), ("a2", 4), ("a3", 1)] {
        waiting(&r, id, HOSTILE, files).await;
    }
    confirm_keys(&r);
    for want in [[0, 3, 1], [0, 0, 1], [0, 0, 0]] {
        r.round_with(one_turn_a_round(3)).await;
        let now = [
            left(&r, "a1").await,
            left(&r, "a2").await,
            left(&r, "a3").await,
        ];
        assert_eq!(now, want);
    }

    // So are its bytes: a file is over the limit alone, and nothing follows it.
    for id in ["b1", "b2"] {
        waiting(&r, id, HOSTILE, 1).await;
    }
    confirm_keys(&r);
    let limits = SendLimits {
        bytes: 1,
        ..one_turn_a_round(3)
    };
    r.round_with(limits).await;
    assert_eq!(left(&r, "b1").await + left(&r, "b2").await, 1);
}

/// With time for more turns, a round goes round until every file is sent, and then ends.
#[tokio::test]
async fn a_round_goes_round_until_no_files_are_left() {
    let mut r = rig().await;
    r.confirm_key();
    for k in ["a", "b", "c"] {
        r.put(k, b"x", StorageClass::Standard).await;
    }
    for id in ["a1", "a2"] {
        waiting(&r, id, HOSTILE, 3).await;
    }
    confirm_keys(&r);
    let limits = SendLimits {
        versions: 2,
        ..SendLimits::default()
    };
    let report = r.round_with(limits).await;
    // Two for each, the second for its last file; a2's shares a turn with a1's.
    assert_eq!(report.passes, 6);
    for id in ["a1", "a2", PROJECT] {
        assert_eq!(left(&r, id).await, 0, "{id}");
    }
    r.assert_settled().await;
}

/// The hostile project's first file takes six turns' time; how many turns the rig's project
/// then gets before it sends again. `round` is how long that round may go on.
async fn turns_after_an_overrun(round: Duration) -> usize {
    let mut r = rig().await;
    r.confirm_key();
    waiting(&r, "a1", HOSTILE, 1).await;
    confirm_keys(&r);
    let limits = SendLimits {
        wall: Duration::from_secs(10),
        round,
        ..one_turn_a_round(1)
    };
    round_held(&mut r, limits, 0, 6 * limits.wall).await;
    assert_eq!(left(&r, "a1").await, 0);

    waiting(&r, "a2", HOSTILE, 1).await;
    confirm_keys(&r);
    for i in 0..10 {
        r.put(&format!("k{i}"), b"x", StorageClass::Standard).await;
    }
    for turns in 0..10 {
        r.round_with(one_turn_a_round(1)).await;
        if left(&r, "a2").await == 0 {
            return turns;
        }
        assert_eq!(left(&r, PROJECT).await, 9 - turns, "the other's turn");
    }
    panic!("never forgiven");
}

/// An owner whose upload ran several turns over sits out as many while others have files to
/// send, but nothing if the round ended with nobody left waiting.
#[tokio::test]
async fn an_upload_that_ran_over_is_paid_for_unless_nobody_waited() {
    // The other's own turn, and the five the hostile one owes.
    assert_eq!(turns_after_an_overrun(Duration::ZERO).await, 6);
    assert_eq!(turns_after_an_overrun(Duration::from_secs(600)).await, 0);
}

/// One round under `limits`, its clock standing still but for the upload after `pass` more,
/// which takes `by`.
async fn round_held(r: &mut Rig, limits: SendLimits, pass: usize, by: Duration) -> RoundReport {
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits,
        file_charge: 0,
    };
    let round = files_round(ctx, MoverKeys::of(&r.keys), &r.svc, &mut r.state);
    with_held_put(&r.s3, pass, by, round).await.unwrap()
}

/// In rounds of several turns, too, an overrun is paid for in turns the others take, not in
/// visits to a round nobody else is left in: they had one turn each, with more to send.
#[tokio::test]
async fn an_overrun_is_paid_for_while_others_still_have_files() {
    let mut r = rig().await;
    r.confirm_key();
    waiting(&r, "a1", HOSTILE, 1).await;
    confirm_keys(&r);
    for i in 0..12 {
        r.put(&format!("k{i:02}"), b"x", StorageClass::Standard)
            .await;
    }
    let limits = SendLimits {
        versions: 1,
        wall: Duration::from_secs(10),
        round: Duration::from_secs(60),
        ..SendLimits::default()
    };
    round_held(&mut r, limits, 0, 6 * limits.wall).await;
    assert_eq!((left(&r, "a1").await, left(&r, PROJECT).await), (0, 12));

    waiting(&r, "a2", HOSTILE, 1).await;
    confirm_keys(&r);
    // The round's time is up in its sixth upload: the other's own turn and the five owed.
    round_held(&mut r, limits, 5, limits.round).await;
    assert_eq!((left(&r, "a2").await, left(&r, PROJECT).await), (1, 6));
    // That one ran over as well: nothing is left owing to a2, which is next.
    round_held(&mut r, limits, 0, limits.round).await;
    assert_eq!((left(&r, "a2").await, left(&r, PROJECT).await), (0, 6));
}

/// A turn goes on after the project the last one reached, so one with files always waiting
/// doesn't keep its owner's others from ever being sent.
#[tokio::test]
async fn a_busy_project_does_not_starve_its_owners_next() {
    let mut r = rig().await;
    r.control.tombstone_project(PROJECT).unwrap().unwrap(); // out of the way
    waiting(&r, "a1", HOSTILE, 8).await;
    waiting(&r, "a2", HOSTILE, 1).await;
    confirm_keys(&r);
    r.round_with(one_turn_a_round(2)).await;
    assert_eq!((left(&r, "a1").await, left(&r, "a2").await), (6, 1));
    r.round_with(one_turn_a_round(2)).await;
    assert_eq!((left(&r, "a1").await, left(&r, "a2").await), (5, 0));
}

/// A turn's time is shared too: once one project's upload used it up, none of its owner's
/// others is passed over in the same turn.
#[tokio::test]
async fn an_owners_projects_share_its_turns_time() {
    let mut r = rig().await;
    r.control.tombstone_project(PROJECT).unwrap().unwrap(); // out of the way
    for id in ["a1", "a2", "a3", "a4"] {
        waiting(&r, id, HOSTILE, 1).await;
    }
    confirm_keys(&r);
    let limits = SendLimits {
        wall: Duration::from_secs(60),
        ..one_turn_a_round(1_000)
    };
    let report = round_held(&mut r, limits, 0, limits.wall).await;
    assert_eq!(report.passes, 1);
    for (id, want) in [("a1", 0), ("a2", 1), ("a3", 1), ("a4", 1)] {
        assert_eq!(left(&r, id).await, want, "{id}");
    }
}

/// A project cut short by its owner's others is first in the owner's next turn within a round
/// as well, before those it hasn't come to.
#[tokio::test]
async fn a_project_cut_short_is_first_in_the_rounds_next_turn() {
    let mut r = rig().await;
    r.control.tombstone_project(PROJECT).unwrap().unwrap(); // out of the way
    for (id, files) in [("a1", 1), ("a2", 4), ("a3", 1)] {
        waiting(&r, id, HOSTILE, files).await;
    }
    confirm_keys(&r);
    let limits = SendLimits {
        versions: 3,
        wall: Duration::from_secs(60),
        round: Duration::from_secs(60),
        ..SendLimits::default()
    };
    // The first turn sends three. The second's first upload lasts till its time, and the
    // round's, is up.
    round_held(&mut r, limits, 3, limits.round).await;
    let now = [
        left(&r, "a1").await,
        left(&r, "a2").await,
        left(&r, "a3").await,
    ];
    assert_eq!(now, [0, 1, 1]);
}

/// A sweep its turn's time cut off goes on in the same round, a page a turn here; so do
/// uploads a dead sender left, more than one pass looks up. Then files are sent.
#[tokio::test]
async fn a_round_goes_on_until_a_project_is_swept_and_resolved() {
    let mut r = rig().await;
    r.confirm_key();
    for k in ["a", "b", "c"] {
        r.put(k, b"x", StorageClass::Standard).await;
    }
    r.round().await;
    r.state = FilesState::default(); // a restart
    let a_page_a_turn = SendLimits {
        wall: Duration::ZERO,
        sweep: 1,
        ..SendLimits::default()
    };
    // The page after the last file finds the end.
    assert_eq!(r.round_with(a_page_a_turn).await.passes, 4);
    assert!(r.state.settled.contains(&r.inc().tag()));

    for i in 0..65 {
        r.put(&format!("k{i:02}"), b"x", StorageClass::Standard)
            .await;
    }
    for job in r.store.next_backup_batch(100).await.unwrap() {
        let id = ObjectId::random().to_hex();
        r.store
            .begin_segment_send(&job, &job.segments[0].id, &id, 1)
            .await
            .unwrap();
    }
    assert_eq!(r.round().await.passes, 2);
    assert_eq!(left(&r, PROJECT).await, 0);
    r.assert_settled().await;
}

/// The provider refuses every upload, the one after `pass` more only after `by`.
async fn round_refused(r: &mut Rig, limits: SendLimits, pass: usize, by: Duration) -> RoundReport {
    r.s3.state().refuse_puts_after = true;
    let report = round_held(r, limits, pass, by).await;
    r.s3.state().refuse_puts_after = false;
    report
}

/// An upload that fails for longer than its turn is tried once a round, not until the round's
/// time is up, whether its turn was a whole one or what its owner's others left. The others'
/// files get the rest of the round.
#[tokio::test]
async fn a_stalled_pass_waits_for_the_next_round() {
    let limits = SendLimits {
        wall: Duration::from_secs(10),
        ..SendLimits::default()
    };
    for before in [0, 1] {
        let mut r = rig().await;
        r.control.tombstone_project(PROJECT).unwrap().unwrap(); // out of the way
        if before > 0 {
            r.project("a0", HOSTILE).await; // passed over first, with nothing to send
            mint_key(&r, "a0");
        }
        waiting(&r, "a1", HOSTILE, 5).await;
        confirm_keys(&r);
        // The second round resolves what the first left pending: that is no headway either.
        for round in 1..=2 {
            let report = round_refused(&mut r, limits, 0, 6 * limits.wall).await;
            assert_eq!(report.passes, before + 1);
            let puts = r.s3.state().puts;
            assert_eq!((puts, left(&r, "a1").await), (round, 5));
            let store = r.svc.pass_store("a1").await.unwrap().unwrap();
            assert_eq!(store.pending_sends(None, 9).await.unwrap().len(), 1);
            r.svc.close_store(store).await;
        }
        assert_eq!(r.round_with(limits).await.passes, before + 1);
        assert_eq!(left(&r, "a1").await, 0);
    }
}

/// The turns an upload took that failed are still owed in the next round while others have files,
/// whether it cut its pass or, after two that failed quickly, ended it.
#[tokio::test]
async fn a_failed_overrun_is_paid_for_in_the_next_round() {
    for quick in [0, 2] {
        let mut r = rig().await;
        r.confirm_key();
        waiting(&r, "a1", HOSTILE, 4).await;
        oldest_refused(&r, "a1", quick).await;
        confirm_keys(&r);
        for i in 0..10 {
            r.put(&format!("k{i}"), b"x", StorageClass::Standard).await;
        }
        let limits = SendLimits {
            wall: Duration::from_secs(10),
            ..SendLimits::default()
        };
        // Both owners' uploads fail, so the round ends with files of both left.
        round_refused(&mut r, limits, quick, 6 * limits.wall).await;
        assert_eq!((left(&r, "a1").await, left(&r, PROJECT).await), (4, 10));
        for turn in 1..=5 {
            r.round_with(one_turn_a_round(1)).await;
            let now = (left(&r, "a1").await, left(&r, PROJECT).await);
            assert_eq!(now, (4, 10 - turn), "the other's turn, {quick} quick");
        }
        r.round_with(one_turn_a_round(1)).await;
        r.round_with(one_turn_a_round(1)).await;
        assert_eq!(
            left(&r, PROJECT).await,
            4,
            "paid: one was a1's, {quick} quick"
        );
    }
}

/// The provider refuses `id`'s `n` oldest files: every try to send one fails, at once.
async fn oldest_refused(r: &Rig, id: &str, n: usize) {
    let store = r.svc.pass_store(id).await.unwrap().unwrap();
    for i in 0..n {
        // Overwriting one keeps its place in the queue.
        store
            .put_object_with(
                "bkt",
                &format!("k{i}"),
                &[7u8; 5_000][..],
                Default::default(),
            )
            .await
            .unwrap();
    }
    let jobs = store.next_backup_batch(n).await.unwrap();
    assert!(jobs.iter().all(|j| j.meta.size == 5_000));
    r.svc.close_store(store).await;
    r.s3.state().refuse_puts_over = Some(5_000);
}

/// Rounds under `limits` in which a1, first in its owner's order, writes two files each, until
/// all others' files are sent but the oldest each has, which the provider refuses.
async fn rounds_behind_a_busy_one(limits: SendLimits, others: &[&str]) -> usize {
    let mut r = rig().await;
    r.control.tombstone_project(PROJECT).unwrap().unwrap(); // out of the way
    waiting(&r, "a1", HOSTILE, 0).await;
    for id in others {
        waiting(&r, id, HOSTILE, 4).await;
        oldest_refused(&r, id, 1).await;
    }
    confirm_keys(&r);
    for round in 1..=12 {
        let store = r.svc.pass_store("a1").await.unwrap().unwrap();
        for k in 0..2 {
            let key = format!("r{round}-{k}");
            store
                .put_object_with("bkt", &key, &b"x"[..], Default::default())
                .await
                .unwrap();
        }
        r.svc.close_store(store).await;
        r.round_with(limits).await;
        let mut most = 0;
        for id in others {
            most = most.max(left(&r, id).await);
        }
        if most == 1 {
            return round;
        }
    }
    panic!("starved");
}

/// A project whose oldest file keeps failing, and which comes last in turns its owner's busy one
/// starts, gets a whole turn too: its other files are sent. So with several such, and with
/// several turns a round, where the last one reached isn't the one that got nowhere.
#[tokio::test]
async fn a_failing_oldest_file_behind_a_busy_project_starves_no_other_file() {
    let one = one_turn_a_round(3);
    let several = SendLimits {
        versions: 3,
        ..SendLimits::default()
    };
    // Every other round starts with the whole turn it is owed, and sends two.
    assert_eq!(rounds_behind_a_busy_one(one, &["a2"]).await, 4);
    assert!(rounds_behind_a_busy_one(one, &["a2", "a3"]).await <= 8);
    assert!(rounds_behind_a_busy_one(several, &["a2"]).await <= 4);
    assert!(rounds_behind_a_busy_one(several, &["a2", "a3"]).await <= 4);
}

/// A pass cut off that did send part of a version goes on in the same round: the retry needs
/// only the rest.
#[tokio::test]
async fn a_cut_pass_that_sent_a_segment_goes_on_in_its_round() {
    let mut r = rig().await;
    r.confirm_key();
    three_segments(&r).await;
    r.put("z", b"last", StorageClass::Standard).await;
    r.s3.state().refuse_puts_after = true;
    let limits = SendLimits {
        wall: Duration::from_secs(10),
        ..SendLimits::default()
    };
    // One segment lands, the second fails after two turns' time; the next pass fails at once
    // and isn't cut.
    let report = round_held(&mut r, limits, 1, 2 * limits.wall).await;
    assert_eq!(report.passes, 2);
    r.s3.state().refuse_puts_after = false;
    r.round().await;
    assert_eq!(left(&r, PROJECT).await, 0);
    r.assert_settled().await;
    assert_eq!(r.versions(), 4, "no segment twice");
}

/// A round names the projects whose files had their turn: not one it ended before, nor one that
/// only had what its owner's others left of a turn, nor one whose key is pending.
#[tokio::test]
async fn a_round_tells_whose_files_had_their_turn() {
    let mut r = rig().await;
    waiting(&r, "a1", HOSTILE, 3).await;
    waiting(&r, "a2", HOSTILE, 3).await;
    r.confirm_key();
    r.put("k", b"mine", StorageClass::Standard).await;
    let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<HashSet<_>>();
    let limits = one_turn_a_round(4);
    assert_eq!(r.round_with(limits).await.served, ids(&["a1"]));
    assert_eq!(r.round_with(limits).await.served, ids(&[PROJECT]));
    assert!(r.round_with(limits).await.served.contains("a2"));
    waiting(&r, "b", "another", 1).await;
    let all = r.round().await;
    assert!(all.keys_pending);
    assert_eq!(all.served, ids(&["a1", "a2", PROJECT]));
}

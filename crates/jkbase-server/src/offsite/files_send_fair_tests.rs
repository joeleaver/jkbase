//! One tenant's many projects against everyone else's files: whose turn it is to send, and
//! what a turn may do. With no time for a second turn, rounds count turns. The rig is
//! `files_send_tests`'.

use super::tests::{PROJECT, Rig, TENANT, rig, with_held_put};
use super::*;
use jkbase_objectstore::StorageClass;
use std::path::Path;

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

/// With time for more turns, a round still gives each project one whole pass and ends.
#[tokio::test]
async fn a_round_ends_when_every_project_had_its_pass() {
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
    assert_eq!(report.passes, 3);
    for id in ["a1", "a2", PROJECT] {
        assert_eq!(left(&r, id).await, 1, "{id}");
    }
    r.round_with(limits).await;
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
    let ctx = FilesCtx {
        control: &r.control,
        sender: &r.sender,
        limits,
    };
    let held = files_round(ctx, MoverKeys::of(&r.keys), &r.svc, &mut r.state);
    with_held_put(&r.s3, 0, 6 * limits.wall, held)
        .await
        .unwrap();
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

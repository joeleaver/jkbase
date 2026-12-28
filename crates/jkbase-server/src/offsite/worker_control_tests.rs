//! When the control store itself is sent. The provider and the worker are `worker_tests`'.

use super::*;
use crate::offsite::control_copy::{CONTROL_STORE_EVERY_SECS, HOURLY_CONTROL_STORE_EVERY};

/// A control-store copy dated a month ahead, by a clock since set right, doesn't put off the
/// next; that one is dated right, so it does.
#[tokio::test]
async fn a_control_store_copy_dated_in_the_future_puts_off_no_other() {
    let h = harness().await;
    let ahead = super::now_unix() + 30 * 24 * 3600;
    h.store.record_control_store_sent(ahead, "v1").unwrap();
    for _ in 0..2 {
        h.worker.round(vec![]).await;
        assert_eq!(h.provider.keys(), ["control-store"]);
    }
}

#[tokio::test]
async fn the_control_store_goes_when_due_even_with_nothing_new() {
    let h = harness().await;
    h.worker.round(vec![]).await;
    assert_eq!(h.provider.keys(), ["control-store"]);
    h.worker.round(vec![]).await;
    assert_eq!(h.provider.keys().len(), 1, "not again within the day");
    h.store
        .record_control_store_sent(now_unix() - CONTROL_STORE_EVERY_SECS, "v1")
        .unwrap();
    h.worker.round(vec![]).await;
    assert_eq!(h.provider.keys().len(), 2);
}

/// A copy cut off before its thread has begun: that thread still writes the snapshot, and removes it.
#[test]
fn a_control_store_copy_cut_off_leaves_no_snapshot() {
    let mut rt = tokio::runtime::Builder::new_current_thread();
    let rt = rt.enable_all().max_blocking_threads(1).build().unwrap();
    rt.block_on(async {
        let h = harness().await;
        let (go, held) = std::sync::mpsc::channel::<()>();
        let busy = tokio::task::spawn_blocking(move || held.recv());
        let send = h.worker.send_control_store();
        let cut = tokio::time::timeout(Duration::ZERO, send).await;
        assert!(cut.is_err(), "it was over before it was cut off");
        go.send(()).unwrap();
        busy.await.unwrap().unwrap();
        // The one thread there is does this after the snapshot.
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        assert!(h.work_dir_is_empty());
        assert!(h.provider.keys().is_empty());
    });
}

/// One the keeper found bad is sent again at once, and once.
#[tokio::test]
async fn a_control_store_copy_found_bad_is_sent_again() {
    let h = harness().await;
    h.store
        .record_control_store_sent(now_unix() - 60, "v1")
        .unwrap();
    h.worker.round(vec![]).await;
    assert!(h.provider.keys().is_empty());
    let state = jkbase_control::store::KeeperState {
        control_bad_unix: Some(now_unix() - 30),
        ..Default::default()
    };
    h.store.put_keeper_state(&state).unwrap();
    for _ in 0..2 {
        h.worker.round(vec![]).await;
        assert_eq!(h.provider.keys(), ["control-store"]);
    }
}

/// The copy sent last gone, or perhaps: another at once, and one only, though the finding stays until
/// the next report. One about a copy sent before that leads to none.
#[tokio::test]
async fn a_control_store_copy_that_is_gone_is_sent_again_once() {
    use jkbase_control::store::{Absence, CopyAbsent, KeeperState, NewestControl};
    let h = harness().await;
    let sent = now_unix() - 60;
    h.store.record_control_store_sent(sent, "gone").unwrap();
    let missing = |version: &str| KeeperState {
        control_newest: Some(NewestControl {
            version_id: version.into(),
            absent: Some(CopyAbsent {
                why: Absence::MayBeGone,
                since_unix: sent,
                said_unix: sent,
            }),
        }),
        ..Default::default()
    };
    h.store.put_keeper_state(&missing("older")).unwrap();
    h.worker.round(vec![]).await;
    assert!(h.provider.keys().is_empty());
    h.store.put_keeper_state(&missing("gone")).unwrap();
    for _ in 0..3 {
        h.worker.round(vec![]).await;
        assert_eq!(h.provider.keys(), ["control-store"]);
    }
    let version = h.store.control_store_version().unwrap().unwrap();
    assert_ne!(version, "gone");
}

/// With `[hourly]`, the control store also goes to the hourly bucket: at most once in the
/// hour, again after it only if its bytes changed, and never as the nightly copy (its clock
/// and the pending keys are untouched: a key is safe only in a copy kept 30 days).
#[tokio::test]
async fn the_hourly_control_store_goes_hourly_and_only_when_changed() {
    let mut h = harness().await;
    let hourly = Arc::<Provider>::default();
    hourly.lock_days.store(2, Ordering::SeqCst);
    let s3 = S3Client::new(S3Config {
        endpoint: serve(hourly.clone()).await,
        region: "r".into(),
        bucket: "b".into(),
        access_key: "AK-H".into(),
        secret_key: "SK".into(),
        allow_http: true,
        forbid_host: None,
    })
    .unwrap();
    h.worker.hourly_locked.set(true);
    h.worker.setup.hourly = Some(
        jkbase_backup::Sender::new(
            s3,
            vec![h.keeper.to_public()],
            StorageClass::Standard,
            h.worker.setup.work_dir.clone(),
        )
        .unwrap(),
    );
    let job = h.project_with_tar("p1");
    let keys = &h.worker.setup.keys;
    h.store
        .ensure_project_data_key("p1", &job.generation, &keys.host_key, &keys.recovery)
        .unwrap();

    h.worker.send_hourly_control_store().await.unwrap();
    assert_eq!(hourly.keys(), ["control-store"]);
    assert!(
        h.provider.keys().is_empty(),
        "nothing in the nightly bucket"
    );
    assert_eq!(h.store.control_store_sent_unix().unwrap(), None);
    assert_eq!(h.store.pending_project_data_keys().unwrap().len(), 1);
    assert!(h.work_dir_is_empty());

    h.worker.send_hourly_control_store().await.unwrap();
    assert_eq!(hourly.keys().len(), 1, "not again within the hour");
    let rewind = |w: &Worker| {
        let (_, hash) = w.hourly_sent.get().unwrap();
        let hour_ago = Instant::now() - HOURLY_CONTROL_STORE_EVERY;
        w.hourly_sent.set(Some((hour_ago, hash)));
    };
    rewind(&h.worker);
    h.worker.send_hourly_control_store().await.unwrap();
    assert_eq!(hourly.keys().len(), 1, "unchanged");
    h.project_with_tar("p2");
    rewind(&h.worker);
    h.worker.send_hourly_control_store().await.unwrap();
    assert_eq!(hourly.keys().len(), 2, "changed, an hour on");
    assert!(h.work_dir_is_empty());
}

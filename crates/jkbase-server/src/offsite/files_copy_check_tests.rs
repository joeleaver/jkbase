//! What a copy concludes from the provider's answers: a listing that isn't one, that leaves
//! out what the bucket holds, or that the key may not read; a nightly list an hourly copy
//! names gone; a bucket whose lock is wrong. The rig is `files_copy_tests`'.

use super::super::config::Setup;
use super::super::copy_job::LostParts;
use super::super::worker::Worker;
use super::tests::{CopyRig, backdated, copy_rig, ids};
use super::*;
use jkbase_backup::names::{OBJECTS, RECORDS};
use std::sync::{Arc, OnceLock};

fn name(id: &str) -> String {
    format!("{OBJECTS}{id}")
}

/// The copy that failed with `err` blamed no part: every one is still named.
async fn assert_nothing_lost(c: &CopyRig, err: &anyhow::Error, parts: usize) {
    assert!(err.downcast_ref::<LostParts>().is_none(), "{err:#}");
    assert_eq!(c.live_part_ids().await.len(), parts, "{err:#}");
    assert!(c.records().is_empty() && c.copies().is_empty());
    c.assert_work_dir_empty();
}

/// An hourly copy checks the nightly lists it names, in the nightly bucket: one missing there
/// fails it with no record and no row, and is forgotten; the next hourly copy lists its parts
/// itself and succeeds.
#[tokio::test]
async fn an_hourly_copy_naming_a_missing_nightly_list_fails_then_recovers() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c", "d"]).await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    let lists = c.recorded_lists().await;
    assert_eq!(lists.len(), 2);
    c.put_sent(&["e"]).await;
    let gone = lists.iter().next().unwrap().clone();
    c.r.s3.state().objects.remove(&name(&gone));

    let err = c.copy(CopySchedule::Hourly).await.unwrap_err();
    assert!(err.to_string().contains("1 part lists"), "{err:#}");
    assert_eq!(c.copies().len(), 1, "the nightly one only");
    assert!(CopyRig::bucket_names(&c.hourly_s3, RECORDS).is_empty());
    assert!(!c.recorded_lists().await.contains(&gone), "forgotten");
    c.assert_work_dir_empty();

    let row = c.new_copy(CopySchedule::Hourly).await;
    assert_eq!(row.schedule, CopySchedule::Hourly);
    let rec = c.record(&c.hourly_s3, &row).await;
    let (list_ids, entries) = c.lists(&rec).await;
    assert!(!list_ids.contains(&gone));
    assert_eq!(ids(&entries), c.live_part_ids().await);
}

/// A 200 that isn't a whole listing fails the copy and loses nothing, whatever it says.
#[tokio::test]
async fn a_body_that_is_no_listing_loses_no_part() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c"]).await;
    for body in ["", "<html></html>", "<ListVersionsResult>"] {
        c.r.s3.state().list_body = Some(body.into());
        let err = c.copy(CopySchedule::Nightly).await.unwrap_err();
        assert_nothing_lost(&c, &err, 3).await;
    }
    c.r.s3.state().list_body = None;
    c.copy(CopySchedule::Nightly).await.unwrap();
}

/// A part a listing leaves out is asked for by itself: held, it is named as usual.
#[tokio::test]
async fn a_part_only_the_listing_misses_is_named() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b", "c"]).await;
    let parts = c.live_part_ids().await;
    let heads = {
        let mut st = c.r.s3.state();
        st.unlisted.insert(name(parts.first().unwrap()));
        st.heads
    };
    c.copy(CopySchedule::Nightly).await.unwrap();
    assert_eq!(c.r.s3.state().heads, heads + 1, "that one only");
    let rec = c.record(&c.r.s3, &c.copies()[0]).await;
    assert_eq!(ids(&c.lists(&rec).await.1), parts);
}

/// A copy asks for at most `confirms` parts one by one. A listing wrong about more fails it
/// with nothing lost; a bucket that did lose more is repaired over several copies.
#[tokio::test]
async fn asking_part_by_part_is_bounded() {
    let mut c = copy_rig(true).await;
    c.confirms = 3;
    c.put_sent(&["a", "b", "c", "d", "e"]).await;
    let parts = c.live_part_ids().await;
    let heads = {
        let mut st = c.r.s3.state();
        st.unlisted = parts.iter().map(|p| name(p)).collect();
        st.heads
    };
    let err = c.copy(CopySchedule::Nightly).await.unwrap_err();
    assert_eq!(c.r.s3.state().heads, heads + 3);
    assert_nothing_lost(&c, &err, 5).await;

    {
        let mut st = c.r.s3.state();
        st.unlisted.clear();
        st.objects.retain(|k, _| !k.starts_with(OBJECTS));
    }
    let err = c.copy(CopySchedule::Nightly).await.unwrap_err();
    assert_eq!(err.downcast_ref::<LostParts>().unwrap().found, 3, "{err:#}");
    assert_eq!(c.r.s3.state().heads, heads + 6);
    c.r.round().await;
    let err = c.copy(CopySchedule::Nightly).await.unwrap_err();
    assert_eq!(err.downcast_ref::<LostParts>().unwrap().found, 2, "{err:#}");
    c.r.round().await;
    c.copy(CopySchedule::Nightly).await.unwrap();
    let rec = c.record(&c.r.s3, &c.copies()[0]).await;
    let named = ids(&c.lists(&rec).await.1);
    assert_eq!(named, c.live_part_ids().await);
    assert!(named.len() == 5 && named.is_disjoint(&parts));
}

/// A listing, or the request for one part, that the key's policy refuses names the missing
/// permission and the bucket, counts as a refusal, and never reads as a part lost.
#[tokio::test]
async fn a_refused_check_names_the_permission_and_loses_no_part() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a", "b"]).await;
    c.r.s3.state().refuse_lists = true;
    let err = c.copy(CopySchedule::Nightly).await.unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("s3:ListBucketVersions"), "{text}");
    assert!(text.contains("bucket jkb-backup "), "{text}");
    assert_nothing_lost(&c, &err, 2).await;
    let r = c.copy_round(&mut CopyState::default()).await;
    assert_eq!((r.failed, r.denied, r.lost_parts), (1, 1, 0));

    let part = c.live_part_ids().await.pop_first().unwrap();
    {
        let mut st = c.r.s3.state();
        st.refuse_lists = false;
        st.unlisted.insert(name(&part));
        st.refuse_gets = true;
    }
    let err = c.copy(CopySchedule::Nightly).await.unwrap_err();
    assert!(format!("{err:#}").contains("s3:GetObject"), "{err:#}");
    assert_nothing_lost(&c, &err, 2).await;
}

/// A wrong hourly lock holds back the hourly index copy and control store only: the nightly
/// bucket gets its control store. Fixed, the next round sends both.
#[tokio::test]
async fn a_wrong_hourly_lock_stops_only_hourly_copies() {
    let mut c = copy_rig(true).await;
    c.put_sent(&["a"]).await;
    backdated(&c, &c.item(), "r/n", 2 * 3600, CopySchedule::Nightly);
    c.r.s3.state().lock_days = 30;
    c.hourly_s3.state().lock_days = 30;
    let CopyRig {
        r,
        hourly_s3,
        hourly,
        work,
        ..
    } = c;
    let setup = Setup {
        sender: r.sender,
        file_charge: 0,
        offer_disk_backups: false,
        hourly,
        keys: r.keys.clone(),
        work_dir: work,
        reports: Default::default(),
    };
    let files = Arc::new(OnceLock::new());
    assert!(files.set(r.svc.clone()).is_ok());
    let w = Worker::new(setup, r.control.clone(), files);
    w.round(vec![]).await;
    assert_eq!(CopyRig::bucket_names(&r.s3, "control-store").len(), 1);
    assert!(CopyRig::bucket_names(&hourly_s3, "").is_empty());

    hourly_s3.state().lock_days = 2;
    w.round(vec![]).await;
    assert_eq!(CopyRig::bucket_names(&hourly_s3, RECORDS).len(), 1);
    assert_eq!(CopyRig::bucket_names(&hourly_s3, "control-store").len(), 1);
}

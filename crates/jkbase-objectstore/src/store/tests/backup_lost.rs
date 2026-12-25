//! A part the provider lost: its version unnamed and queued, its list forgotten, the counters
//! exact, the lost file in no outbox; once sent again it is named under its new file.

use super::backup::*;
use super::*;
use crate::PartListRow;

/// Send `job`'s segments not yet uploaded as files `f<tag>-<segment>`.
async fn upload_as(s: &ObjectStore, job: &BackupJob, tag: &str) {
    for seg in job
        .segments
        .iter()
        .filter(|g| !job.uploaded.contains(&g.id))
    {
        let sent = SentSegment {
            file_id: format!("f{tag}-{}", seg.id),
            ..sent_for(seg)
        };
        s.begin_segment_send(job, &seg.id, &sent.file_id, sent.sealed_size)
            .await
            .unwrap();
        s.finish_segment_send(&seg.id, &sent, md5(s, seg).await)
            .await
            .unwrap();
    }
}

fn list_of(id: &str) -> PartListRow {
    PartListRow {
        sent: SentSegment {
            file_id: id.into(),
            ..sent_for(&SegRef {
                id: "x".into(),
                size: 1,
                remote: None,
            })
        },
        entries: 2,
    }
}

#[tokio::test]
async fn a_lost_part_is_unnamed_queued_and_sent_again() {
    let dir = root("bk-lost");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "one", &b"one"[..], "text/plain", None)
        .await
        .unwrap();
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
    for k in ["one", "mp"] {
        let j = job(&s, "bkt", k).await;
        upload_as(&s, &j, "1").await;
        assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Named);
    }
    let one = job_segments(&s, "one");
    let mp = job_segments(&s, "mp");
    let file = |seg: &str| format!("f1-{seg}");
    // One list holds `one` and the multipart's tail.
    let members = vec![
        (one[0].clone(), file(&one[0])),
        (mp[1].clone(), file(&mp[1])),
    ];
    s.record_part_list(&list_of("L"), members).await.unwrap();
    s.record_part_list(&list_of("M"), vec![(mp[0].clone(), file(&mp[0]))])
        .await
        .unwrap();
    assert!(queued(&s).await.is_empty());
    let named = s.backup_named().await.unwrap();
    let (seq, _) = s.backup_copy_seq().await.unwrap();

    // The multipart's tail is lost; a stale report (another file) and an unknown segment
    // are not.
    let lost = vec![
        (mp[1].clone(), file(&mp[1])),
        (one[0].clone(), "f0-older".into()),
        ("nope".into(), "f-nope".into()),
    ];
    assert_eq!(s.lost_parts(&lost).await.unwrap(), 1);
    assert_backup_exact(&s);
    assert_eq!(s.backup_named().await.unwrap().1, named.1 - 1);
    assert!(s.backup_copy_seq().await.unwrap().0 > seq);
    let lists: Vec<String> = s
        .part_lists()
        .await
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(lists, ["M"], "the list holding it is forgotten");
    // The head part, still at the provider, goes to the outbox; the lost tail doesn't.
    let out: Vec<String> = outbox(&s).await.into_iter().map(|(id, _)| id).collect();
    assert_eq!(out, [file(&mp[0])]);
    let j = job(&s, "bkt", "mp").await;
    assert!(j.uploaded.is_empty(), "sent whole again");
    assert_eq!(queued(&s).await.len(), 1);

    // A repeat does nothing.
    let before = s.backup_copy_seq().await.unwrap();
    assert_eq!(s.lost_parts(&lost).await.unwrap(), 0);
    assert_eq!(s.backup_copy_seq().await.unwrap(), before);

    s.forget_unnamed(&out).await.unwrap();
    upload_as(&s, &j, "2").await;
    assert_eq!(s.mark_sent(&j).await.unwrap(), MarkOutcome::Named);
    assert_backup_exact(&s);
    assert_eq!(s.backup_named().await.unwrap(), named);
    assert!(queued(&s).await.is_empty());
    let d = root("bk-lost-copy");
    std::fs::create_dir_all(&d).unwrap();
    s.backup_snapshot(&d.join("copy.redb")).await.unwrap();
    let files: Vec<String> = crate::BackupCopyReader::open(&d.join("copy.redb"))
        .unwrap()
        .parts(None, usize::MAX)
        .unwrap()
        .into_iter()
        .filter(|p| mp.contains(&p.segment))
        .map(|p| p.sent.file_id)
        .collect();
    assert!(files.iter().all(|f| f.starts_with("f2-")), "{files:?}");
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A lost part of a version sent but not yet named only loses its row: the sender sends that
/// segment again when it gets back to the version.
#[tokio::test]
async fn a_lost_part_of_an_unnamed_send_is_sent_again() {
    let dir = root("bk-lost-unnamed");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.put_object("bkt", "k", &b"v"[..], "text/plain", None)
        .await
        .unwrap();
    let j = job(&s, "bkt", "k").await;
    upload_as(&s, &j, "1").await;
    let seg = j.segments[0].id.clone();
    assert_eq!(
        job(&s, "bkt", "k").await.uploaded,
        std::slice::from_ref(&seg)
    );
    assert_eq!(
        s.lost_parts(&[(seg.clone(), format!("f1-{seg}"))])
            .await
            .unwrap(),
        1
    );
    assert!(job(&s, "bkt", "k").await.uploaded.is_empty());
    assert!(outbox(&s).await.is_empty());
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The segment ids of `key`'s named version.
fn job_segments(s: &ObjectStore, key: &str) -> Vec<String> {
    row(s, "bkt", key)
        .segments
        .iter()
        .map(|g| g.id.clone())
        .collect()
}

/// A copy's parts in file-id order, leaving out the members of skipped lists, and counting
/// every list's members.
#[tokio::test]
async fn parts_come_by_file_id() {
    let dir = root("bk-by-file");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    for k in ["a", "b", "c", "d"] {
        s.put_object("bkt", k, k.as_bytes(), "text/plain", None)
            .await
            .unwrap();
        send(&s, "bkt", k).await;
    }
    let segs: Vec<String> = ["a", "b"]
        .iter()
        .map(|k| job_segments(&s, k)[0].clone())
        .collect();
    let members = segs.iter().map(|g| (g.clone(), format!("f-{g}"))).collect();
    s.record_part_list(&list_of("L"), members).await.unwrap();
    let d = root("bk-by-file-copy");
    std::fs::create_dir_all(&d).unwrap();
    s.backup_snapshot(&d.join("copy.redb")).await.unwrap();
    let reader = crate::BackupCopyReader::open(&d.join("copy.redb")).unwrap();
    let skip = ["L".to_string()].into_iter().collect();
    let limit = ReadLimit::bytes_per_sec(1 << 40);
    let sorted = reader.order_by_file(&d.join("order.redb"), &skip, &limit);
    let (order, live) = sorted.unwrap();
    let rows = reader.parts(None, 10).unwrap();
    let bytes: usize = rows
        .iter()
        .map(|r| serde_json::to_vec(r).unwrap().len())
        .sum();
    assert_eq!(
        limit.taken(),
        bytes as u64,
        "every row read, skipped or not"
    );
    assert_eq!(live.get("L"), Some(&2));
    let ids = |p: Vec<ViewPart>| p.into_iter().map(|p| p.sent.file_id).collect::<Vec<_>>();
    let first = ids(order.page(None, 1).unwrap());
    let rest = ids(order.page(Some(&first[0]), 10).unwrap());
    let mut all = [first, rest].concat();
    assert_eq!(all.len(), 2, "a and b are skipped");
    let sorted = {
        let mut v = all.clone();
        v.sort();
        v
    };
    assert_eq!(all, sorted);
    all.retain(|f| segs.iter().any(|g| f.ends_with(g.as_str())));
    assert!(all.is_empty());
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&dir);
}

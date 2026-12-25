//! Files recorded in groups: each step for all of them or for none, and each version's outcome its
//! own.

use super::backup::*;
use super::*;

pub(super) async fn objects(tag: &str, keys: &[&str]) -> (PathBuf, ObjectStore) {
    let dir = root(tag);
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    for k in keys {
        put(&s, k, b"payload").await;
    }
    (dir, s)
}

async fn put(s: &ObjectStore, key: &str, body: &'static [u8]) {
    s.put_object("bkt", key, body, "text/plain", None)
        .await
        .unwrap();
}

pub(super) fn upload_of(job: &BackupJob) -> GroupUpload {
    let sent = sent_for(&job.segments[0]);
    GroupUpload {
        job: job.clone(),
        segment: job.segments[0].id.clone(),
        file_id: sent.file_id,
        sealed_size: sent.sealed_size,
    }
}

pub(super) fn sent_of(job: &BackupJob, body: &[u8]) -> GroupSent {
    GroupSent {
        job: job.clone(),
        segment: job.segments[0].id.clone(),
        sent: sent_for(&job.segments[0]),
        md5: Md5::digest(body).into(),
    }
}

async fn pending(s: &ObjectStore) -> usize {
    s.pending_sends(None, 99).await.unwrap().len()
}

/// In one group: a version named, one overwritten since (named, as it is still the newest
/// off-host), one deleted since (its file to the outbox), one read altered (kept, unnamed), and one
/// never uploaded, whose row goes.
#[tokio::test]
async fn each_of_a_group_ends_by_its_own_key() {
    let keys = ["fine", "newer", "gone", "altered", "never"];
    let (dir, s) = objects("bk-group-each", &keys).await;
    let mut jobs = Vec::new();
    for k in keys {
        jobs.push(job(&s, "bkt", k).await);
    }
    s.begin_group_send(jobs.iter().map(upload_of).collect())
        .await
        .unwrap();
    assert_eq!(pending(&s).await, 5);
    let waiting = s.pending_versions().await.unwrap();
    assert!(waiting.contains(&("bkt".into(), "gone".into(), jobs[2].change)));
    assert_eq!(waiting.len(), 5);
    put(&s, "newer", b"another").await;
    s.delete_object("bkt", "gone").await.unwrap();
    let mut sent: Vec<_> = jobs[..4].iter().map(|j| sent_of(j, b"payload")).collect();
    sent[3].md5 = Md5::digest(b"paYload").into();
    let never = vec![jobs[4].segments[0].id.clone()];
    let outcomes = s.finish_group_send(sent, never).await.unwrap();
    use MarkOutcome::*;
    assert_eq!(outcomes, [Named, Named, Stale, Altered]);
    assert_eq!(pending(&s).await, 0);
    let out = outbox(&s).await;
    let gone = sent_for(&jobs[2].segments[0]).file_id;
    assert_eq!(out.iter().map(|(id, _)| id).collect::<Vec<_>>(), [&gone]);
    assert_eq!(s.backup_named().await.unwrap().1, 2);
    assert_backup_exact(&s);
    let left: Vec<_> = queued(&s).await.into_iter().map(|j| j.key).collect();
    assert_eq!(
        left,
        ["newer", "altered", "never"],
        "an overwritten key keeps its place"
    );

    // Altered, then deleted: let go of, its file goes to the outbox too.
    assert_eq!(s.release_jobs(&jobs).await.unwrap(), 0, "still live");
    s.delete_object("bkt", "altered").await.unwrap();
    assert_eq!(s.release_jobs(&jobs).await.unwrap(), 1);
    assert_eq!(outbox(&s).await.len(), 2);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// One that may not be begun, or a record that isn't of its journalled upload, stops the step for
/// all: nothing is journalled, recorded, named or dropped.
#[tokio::test]
async fn a_bad_row_leaves_the_whole_group_undone() {
    let (dir, s) = objects("bk-group-bad", &["a", "b", "c"]).await;
    let mut jobs = Vec::new();
    for k in ["a", "b", "c"] {
        jobs.push(job(&s, "bkt", k).await);
    }
    let mut files: Vec<_> = jobs.iter().map(upload_of).collect();
    files[2].file_id = String::new();
    assert!(s.begin_group_send(files.clone()).await.is_err());
    assert_eq!(pending(&s).await, 0);

    files[2] = upload_of(&jobs[2]);
    s.begin_group_send(files).await.unwrap();
    let mut sent: Vec<_> = jobs[..2].iter().map(|j| sent_of(j, b"payload")).collect();
    sent[1].sent.file_id = "another".into();
    let never = vec![jobs[2].segments[0].id.clone()];
    let bad = s.finish_group_send(sent.clone(), never.clone()).await;
    assert!(bad.is_err());
    assert_eq!(pending(&s).await, 3);
    assert_eq!(s.backup_named().await.unwrap(), (0, 0));
    assert_backup_exact(&s);

    sent[1] = sent_of(&jobs[1], b"payload");
    s.finish_group_send(sent, never).await.unwrap();
    assert_eq!(s.backup_named().await.unwrap().1, 2);
    assert_backup_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

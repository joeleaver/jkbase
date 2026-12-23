//! The job against a versioned in-memory S3 over local HTTP: what reaches the provider, in
//! which order, and what the catalogue says afterwards.

use super::*;
use crate::offsite::keys::BackupKeys;
use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use jkbase_backup::record::{open_record, open_retire_note};
use jkbase_control::store::{Project, ProjectState};
use jkbase_s3::{S3Client, S3Config, StorageClass};
use jkbase_seal::{HostKey, Identity};
use sha2::Digest;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Every PUT in order, as (key, version, body); `fail` makes every request a 500, and
/// `miss_heads` makes that many HEADs of data files (`o/`) answer 404 as if never stored;
/// `lock_days` is the bucket's Compliance default retention (0: no Object Lock), and
/// `deny_lock` refuses to say (403).
#[derive(Default)]
struct Provider {
    puts: Mutex<Vec<(String, String, Vec<u8>)>>,
    fail: AtomicBool,
    miss_heads: AtomicUsize,
    lock_days: AtomicU64,
    deny_lock: AtomicBool,
}

impl Provider {
    fn keys(&self) -> Vec<String> {
        let puts = self.puts.lock().unwrap();
        puts.iter()
            .map(|(k, _, _)| match k.split_once('/') {
                Some((prefix, _)) => format!("{prefix}/"),
                None => k.clone(),
            })
            .collect()
    }

    fn bodies(&self, prefix: &str) -> Vec<Vec<u8>> {
        let puts = self.puts.lock().unwrap();
        puts.iter()
            .filter(|(k, _, _)| k.starts_with(prefix))
            .map(|(_, _, b)| b.clone())
            .collect()
    }
}

async fn serve(p: Arc<Provider>) -> String {
    let app = axum::Router::new().fallback(
        move |method: Method, uri: Uri, _h: HeaderMap, body: Bytes| {
            let p = p.clone();
            async move {
                if p.fail.load(Ordering::SeqCst) {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        HeaderMap::new(),
                        Vec::new(),
                    );
                }
                if matches!(uri.query(), Some("object-lock" | "object-lock=")) {
                    if p.deny_lock.load(Ordering::SeqCst) {
                        let body = b"<Error><Code>AccessDenied</Code></Error>".to_vec();
                        return (StatusCode::FORBIDDEN, HeaderMap::new(), body);
                    }
                    return match p.lock_days.load(Ordering::SeqCst) {
                        0 => (
                            StatusCode::NOT_FOUND,
                            HeaderMap::new(),
                            b"<Error><Code>ObjectLockConfigurationNotFoundError</Code></Error>"
                                .to_vec(),
                        ),
                        days => (
                            StatusCode::OK,
                            HeaderMap::new(),
                            format!(
                                "<ObjectLockConfiguration><ObjectLockEnabled>Enabled\
                                 </ObjectLockEnabled><Rule><DefaultRetention><Mode>COMPLIANCE\
                                 </Mode><Days>{days}</Days></DefaultRetention></Rule>\
                                 </ObjectLockConfiguration>"
                            )
                            .into_bytes(),
                        ),
                    };
                }
                let key = uri.path().trim_start_matches("/b/").to_string();
                let version = uri
                    .query()
                    .and_then(|q| q.strip_prefix("versionId="))
                    .map(str::to_string);
                let mut headers = HeaderMap::new();
                let mut puts = p.puts.lock().unwrap();
                if method == Method::PUT {
                    let v = format!("v{}", puts.len() + 1);
                    headers.insert("x-amz-version-id", v.parse().unwrap());
                    puts.push((key, v, body.to_vec()));
                    return (StatusCode::OK, headers, Vec::new());
                }
                let missed = method == Method::HEAD
                    && key.starts_with("o/")
                    && p.miss_heads
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_ok();
                let found = puts
                    .iter()
                    .find(|(k, v, _)| *k == key && Some(v) == version.as_ref())
                    .filter(|_| !missed);
                match (method, found) {
                    (Method::HEAD, Some((_, v, b))) => {
                        headers.insert("x-amz-version-id", v.parse().unwrap());
                        headers.insert("content-length", b.len().into());
                        headers.insert(
                            "last-modified",
                            "Wed, 16 Dec 2026 00:00:00 GMT".parse().unwrap(),
                        );
                        (StatusCode::OK, headers, Vec::new())
                    }
                    _ => (StatusCode::NOT_FOUND, headers, Vec::new()),
                }
            }
        },
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

struct Harness {
    dir: tempfile::TempDir,
    store: Store,
    provider: Arc<Provider>,
    keeper: Identity,
    worker: Worker,
}

async fn harness() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("ctl.redb")).unwrap();
    let provider = Arc::<Provider>::default();
    provider.lock_days.store(30, Ordering::SeqCst);
    let s3 = S3Client::new(S3Config {
        endpoint: serve(provider.clone()).await,
        region: "r".into(),
        bucket: "b".into(),
        access_key: "AK".into(),
        secret_key: "SK".into(),
        allow_http: true,
        forbid_host: None,
    })
    .unwrap();
    let keeper = Identity::generate();
    let recovery = Identity::generate().to_public();
    let work_dir = dir.path().join("work");
    std::fs::create_dir(&work_dir).unwrap();
    let sender = jkbase_backup::Sender::new(
        s3,
        vec![keeper.to_public(), recovery.clone()],
        StorageClass::Standard,
        work_dir.clone(),
    )
    .unwrap();
    let setup = Setup {
        sender,
        hourly: None,
        keys: Arc::new(BackupKeys {
            host_key: HostKey::create_file(&dir.path().join("host.key")).unwrap(),
            recovery,
        }),
        work_dir,
        reports: Default::default(),
    };
    let worker = Worker::new(setup, store.clone(), Default::default());
    Harness {
        dir,
        store,
        provider,
        keeper,
        worker,
    }
}

impl Harness {
    /// A project with a database backup tar; returns its copy job.
    fn project_with_tar(&self, id: &str) -> DbCopy {
        self.store
            .create_project(&Project {
                id: id.into(),
                name: id.into(),
                tenant_id: Some("t1".into()),
                current_version: None,
                state: ProjectState::Stopped,
                vm_ip: None,
                domains: Vec::new(),
                generation: None,
                offsite_backup: false,
            })
            .unwrap();
        self.store.set_deployed_tier(id, "colocated").unwrap();
        self.copy_of(id)
    }

    /// A fresh backup tar of `id`'s current database.
    fn copy_of(&self, id: &str) -> DbCopy {
        let tar = self.dir.path().join(format!("{id}.tar"));
        let data = format!("made-up database of {id}").repeat(100);
        std::fs::write(&tar, &data).unwrap();
        let db = self.store.db_incarnation(id).unwrap().unwrap();
        DbCopy {
            project_id: id.into(),
            generation: db.project_generation,
            db_incarnation: db.incarnation,
            tar,
            tar_sha256: format!("{:x}", sha2::Sha256::digest(data)),
            taken_unix: now_unix(),
        }
    }

    fn live_db_items(&self, id: &str) -> Vec<jkbase_backup::ItemId> {
        self.store
            .list_backup_items(id)
            .unwrap()
            .into_iter()
            .filter(|(_, i)| i.kind == ItemKind::Database && i.retired_unix.is_none())
            .map(|(id, _)| id)
            .collect()
    }

    fn work_dir_is_empty(&self) -> bool {
        std::fs::read_dir(self.dir.path().join("work"))
            .unwrap()
            .next()
            .is_none()
    }
}

#[tokio::test]
async fn a_first_copy_sends_the_key_home_before_using_it() {
    let mut h = harness().await;
    let job = h.project_with_tar("p1");
    h.worker.round(vec![job.clone()]).await;
    // P0-KEY-1: the control store holding the new key, then the file, its record, and the
    // control store again so the catalogue row is off-host too.
    assert_eq!(
        h.provider.keys(),
        ["control-store", "o/", "r/", "control-store"]
    );
    let state = h
        .store
        .project_data_key("p1", &job.generation, &h.worker.setup.keys.host_key)
        .unwrap();
    assert!(matches!(state, DataKeyState::Confirmed { .. }));

    let record = open_record(&h.keeper, &h.provider.bodies("r/")[0]).unwrap();
    let items = h.store.list_backup_items("p1").unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(record.item, items[0].0);
    assert_eq!(record.kind, ItemKind::Database);
    assert_eq!(record.files.len(), 1);
    let copies = h.store.list_backup_copies(&items[0].0).unwrap();
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].taken_unix, job.taken_unix);
    // With which the host key alone brings it back.
    let main = catalogue_file(&record.files[0]);
    assert_eq!(copies[0].main.as_ref(), Some(&main));
    assert!(
        h.work_dir_is_empty(),
        "sealed temp files and snapshots are removed"
    );

    // A second copy the same day goes without a key round-trip; a third is over the allowance.
    h.worker.round(vec![job.clone()]).await;
    h.worker.round(vec![job]).await;
    assert_eq!(h.provider.bodies("o/").len(), 2);
    assert_eq!(h.provider.bodies("r/").len(), 2);
    assert_eq!(h.provider.keys().last().unwrap(), "control-store");
}

#[tokio::test]
async fn a_project_deleted_or_recreated_since_the_backup_gets_nothing() {
    let mut h = harness().await;
    let mut job = h.project_with_tar("p1");
    job.generation = "an-older-incarnation".into();
    h.worker.round(vec![job.clone()]).await;
    assert!(h.provider.bodies("o/").is_empty());
    assert!(h.store.list_backup_items("p1").unwrap().is_empty());
    let real = h.store.project_generation("p1").unwrap().unwrap();
    let state = h
        .store
        .project_data_key("p1", &real, &h.worker.setup.keys.host_key)
        .unwrap();
    assert!(
        matches!(state, DataKeyState::Missing),
        "no key minted for the old one"
    );
}

#[tokio::test]
async fn a_delete_sends_a_retire_note_then_the_control_store_once() {
    let mut h = harness().await;
    let job = h.project_with_tar("p1");
    h.worker.round(vec![job]).await;
    let item = h.store.list_backup_items("p1").unwrap()[0].0;
    let before = h.provider.keys().len();

    h.store.tombstone_project("p1").unwrap();
    h.worker.round(vec![]).await;
    assert_eq!(h.provider.keys()[before..], ["t/", "control-store"]);
    let note = open_retire_note(&h.keeper, &h.provider.bodies("t/")[0]).unwrap();
    assert_eq!(note.item, item);
    assert!(h.store.pending_retire_notes().unwrap().is_empty());

    // Nothing new and the control store not due: a quiet round sends nothing.
    h.worker.round(vec![]).await;
    assert_eq!(h.provider.keys().len(), before + 2);
}

/// A control-store copy dated a month ahead, by a clock since set right, doesn't put off the
/// next; that one is dated right, so it does.
#[tokio::test]
async fn a_control_store_copy_dated_in_the_future_puts_off_no_other() {
    let mut h = harness().await;
    let ahead = super::now_unix() + 30 * 24 * 3600;
    h.store.record_control_store_sent(ahead).unwrap();
    for _ in 0..2 {
        h.worker.round(vec![]).await;
        assert_eq!(h.provider.keys(), ["control-store"]);
    }
}

#[tokio::test]
async fn a_failing_provider_changes_nothing_and_the_next_round_catches_up() {
    let mut h = harness().await;
    let job = h.project_with_tar("p1");
    // The locks were found right before the provider started failing.
    h.worker.nightly_locked = true;
    h.provider.fail.store(true, Ordering::SeqCst);
    h.worker.round(vec![job.clone()]).await;
    assert!(h.provider.keys().is_empty());
    assert_eq!(h.store.control_store_sent_unix().unwrap(), None);
    let state = h
        .store
        .project_data_key("p1", &job.generation, &h.worker.setup.keys.host_key)
        .unwrap();
    assert!(
        matches!(state, DataKeyState::Pending { .. }),
        "never confirmed by a failed copy"
    );
    assert!(h.work_dir_is_empty());

    h.provider.fail.store(false, Ordering::SeqCst);
    h.worker.round(vec![job]).await;
    assert_eq!(
        h.provider.keys(),
        ["control-store", "o/", "r/", "control-store"]
    );
}

#[tokio::test]
async fn a_pruned_tar_is_skipped_and_the_rest_of_the_round_runs() {
    let mut h = harness().await;
    let gone = h.project_with_tar("p1");
    std::fs::remove_file(&gone.tar).unwrap();
    let kept = h.project_with_tar("p2");
    h.worker.round(vec![gone, kept]).await;
    assert_eq!(h.provider.bodies("o/").len(), 1);
    assert!(
        h.store
            .list_backup_items("p1")
            .unwrap()
            .iter()
            .all(|(item, _)| { h.store.list_backup_copies(item).unwrap().is_empty() })
    );
    assert_eq!(h.provider.keys().last().unwrap(), "control-store");
}

/// A tar whose bytes changed on disk since the database gave them isn't sent: the copy before it
/// stays the last.
#[tokio::test]
async fn a_tar_altered_on_disk_is_not_sent() {
    let mut h = harness().await;
    let good = h.project_with_tar("p1");
    h.worker.round(vec![good]).await;
    let item = h.store.list_backup_items("p1").unwrap()[0].0;
    let copies = h.store.list_backup_copies(&item).unwrap();
    assert_eq!(copies.len(), 1);

    let bad = h.copy_of("p1");
    let mut data = std::fs::read(&bad.tar).unwrap();
    data[1000] ^= 1;
    std::fs::write(&bad.tar, data).unwrap();
    h.worker.round(vec![bad]).await;
    assert_eq!(h.provider.bodies("o/").len(), 1, "nothing uploaded");
    assert_eq!(h.store.list_backup_copies(&item).unwrap(), copies);
    assert!(h.work_dir_is_empty());
}

#[tokio::test]
async fn the_control_store_goes_when_due_even_with_nothing_new() {
    let mut h = harness().await;
    h.worker.round(vec![]).await;
    assert_eq!(h.provider.keys(), ["control-store"]);
    h.worker.round(vec![]).await;
    assert_eq!(h.provider.keys().len(), 1, "not again within the day");
    h.store
        .record_control_store_sent(now_unix() - CONTROL_STORE_EVERY_SECS)
        .unwrap();
    h.worker.round(vec![]).await;
    assert_eq!(h.provider.keys().len(), 2);
}

/// One the keeper found bad is sent again at once, and once.
#[tokio::test]
async fn a_control_store_copy_found_bad_is_sent_again() {
    let mut h = harness().await;
    h.store.record_control_store_sent(now_unix() - 60).unwrap();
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

#[tokio::test]
async fn a_database_dropped_between_offer_and_round_sends_nothing_and_leaves_no_live_item() {
    let mut h = harness().await;
    h.project_with_tar("p1");
    h.worker.round(vec![h.copy_of("p1")]).await;
    let old = h.live_db_items("p1");
    assert_eq!(old.len(), 1);

    // Queued, then the tenant drops the database before the round runs.
    let queued = h.copy_of("p1");
    assert_eq!(h.store.record_db_dropped("p1").unwrap(), 1);
    h.worker.round(vec![queued]).await;
    assert_eq!(
        h.provider.bodies("o/").len(),
        1,
        "no copy of the dropped database"
    );
    assert!(h.live_db_items("p1").is_empty());
    assert_eq!(h.store.list_backup_copies(&old[0]).unwrap().len(), 1);
    let note = open_retire_note(&h.keeper, &h.provider.bodies("t/")[0]).unwrap();
    assert_eq!(note.item, old[0]);

    // The next database is a new item; it never joins the old one.
    h.store.set_deployed_tier("p1", "dedicated").unwrap();
    h.worker.round(vec![h.copy_of("p1")]).await;
    let new = h.live_db_items("p1");
    assert_eq!(new.len(), 1);
    assert_ne!(new[0], old[0]);
    assert_eq!(h.store.list_backup_copies(&old[0]).unwrap().len(), 1);
}

#[tokio::test]
async fn a_file_the_provider_lost_is_sent_again_and_the_record_names_the_resend() {
    let mut h = harness().await;
    let job = h.project_with_tar("p1");
    h.provider.miss_heads.store(1, Ordering::SeqCst);
    h.worker.round(vec![job]).await;
    let files: Vec<String> = {
        let puts = h.provider.puts.lock().unwrap();
        puts.iter()
            .filter(|(k, _, _)| k.starts_with("o/"))
            .map(|(_, v, _)| v.clone())
            .collect()
    };
    assert_eq!(
        files.len(),
        2,
        "sent again after the presence check missed it"
    );
    let record = open_record(&h.keeper, &h.provider.bodies("r/")[0]).unwrap();
    assert_eq!(record.files[0].version_id, files[1]);
}

#[tokio::test]
async fn a_file_still_missing_after_the_resend_gets_no_record() {
    let mut h = harness().await;
    let job = h.project_with_tar("p1");
    h.provider.miss_heads.store(2, Ordering::SeqCst);
    h.worker.round(vec![job]).await;
    assert_eq!(h.provider.bodies("o/").len(), 2);
    assert!(
        h.provider.bodies("r/").is_empty(),
        "no record names an unconfirmed file"
    );
    let item = h.live_db_items("p1")[0];
    assert!(h.store.list_backup_copies(&item).unwrap().is_empty());
    assert!(h.work_dir_is_empty());
}

#[tokio::test]
async fn one_tenant_flooding_the_queue_does_not_crowd_out_another() {
    let mut h = harness().await;
    h.project_with_tar("flood");
    h.project_with_tar("quiet");
    let queue = super::super::queue::Queue::new();
    for _ in 0..500 {
        queue.offer(h.copy_of("flood"));
    }
    queue.offer(h.copy_of("quiet"));
    for _ in 0..500 {
        queue.offer(h.copy_of("flood"));
    }
    h.worker.round(queue.drain()).await;
    assert_eq!(h.provider.bodies("o/").len(), 2, "one copy each");
    for p in ["flood", "quiet"] {
        let item = h.live_db_items(p)[0];
        assert_eq!(h.store.list_backup_copies(&item).unwrap().len(), 1, "{p}");
    }
}

#[tokio::test]
async fn a_bad_retire_queue_entry_does_not_hold_up_the_rest() {
    let mut h = harness().await;
    h.project_with_tar("p1");
    h.worker.round(vec![h.copy_of("p1")]).await;
    let item = h.live_db_items("p1")[0];
    h.store.record_db_dropped("p1").unwrap();
    // Sorts before the real one, so a `?` on it would stop the round before that note.
    let zeros = "0".repeat(item.to_hex().len());
    let bad = jkbase_backup::ItemId::from_hex(&zeros).unwrap();
    jkbase_control::store::test_support::queue_retire_note_raw(&h.store, &bad);
    assert_eq!(h.worker.send_retire_notes().await.unwrap(), 1);
    let note = open_retire_note(&h.keeper, &h.provider.bodies("t/")[0]).unwrap();
    assert_eq!(note.item, item);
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
    h.worker.hourly_locked = true;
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
    let rewind = |w: &mut Worker| {
        let (_, hash) = w.hourly_sent.unwrap();
        w.hourly_sent = Some((Instant::now() - HOURLY_CONTROL_STORE_EVERY, hash));
    };
    rewind(&mut h.worker);
    h.worker.send_hourly_control_store().await.unwrap();
    assert_eq!(hourly.keys().len(), 1, "unchanged");
    h.project_with_tar("p2");
    rewind(&mut h.worker);
    h.worker.send_hourly_control_store().await.unwrap();
    assert_eq!(hourly.keys().len(), 2, "changed, an hour on");
    assert!(h.work_dir_is_empty());
}

/// A bucket whose Object Lock isn't on, or keeps copies the wrong number of days, gets
/// nothing, and no key is minted for it. The database copies offered meanwhile are kept, the
/// newest of each project: fixed, the next round sends them, with none offered again.
#[tokio::test]
async fn a_bucket_with_the_wrong_lock_gets_nothing() {
    let mut h = harness().await;
    let job = h.project_with_tar("p1");
    for days in [0, 1, 31] {
        h.provider.lock_days.store(days, Ordering::SeqCst);
        h.worker.round(vec![job.clone()]).await;
        assert!(h.provider.keys().is_empty(), "{days} days");
        assert_eq!(h.store.control_store_sent_unix().unwrap(), None);
    }
    h.provider.lock_days.store(30, Ordering::SeqCst);
    h.worker.round(vec![]).await;
    assert_eq!(
        h.provider.keys(),
        ["control-store", "o/", "r/", "control-store"]
    );
}

/// A lock the key may not read is refused like a wrong one, but reported as what it is: the
/// permission and the bucket, not a lock to fix.
#[tokio::test]
async fn a_refused_lock_check_names_the_permission() {
    let mut h = harness().await;
    let job = h.project_with_tar("p1");
    h.provider.deny_lock.store(true, Ordering::SeqCst);
    let err = check_lock(&h.worker.setup.sender, NIGHTLY_LOCK_DAYS).await;
    let text = format!("{:#}", err.unwrap_err());
    assert!(
        text.contains("s3:GetBucketObjectLockConfiguration"),
        "{text}"
    );
    assert!(text.contains("bucket b "), "{text}");
    assert!(!text.contains("must have Object Lock"), "{text}");
    h.worker.round(vec![job]).await;
    assert!(h.provider.keys().is_empty(), "nothing sent unchecked");

    h.provider.deny_lock.store(false, Ordering::SeqCst);
    h.worker.round(vec![]).await;
    assert_eq!(h.provider.bodies("r/").len(), 1, "the kept database copy");
}

/// A round that may send nothing still notes that a project's first index copy is due, and one
/// two days on reports it, once: whatever is wrong, the missing copies are not silent.
#[tokio::test]
async fn a_round_that_sends_nothing_still_notes_and_reports_late_copies() {
    let mut h = harness().await;
    h.provider.lock_days.store(0, Ordering::SeqCst); // the wrong lock
    h.project_with_tar("p");
    let data = h.dir.path().join("data");
    drop(jkbase_objectstore::ObjectStore::open(data.join("objectstore/p")).unwrap());
    let svc = Arc::new(crate::objectstore_service::ObjectStoreService::new(
        data,
        h.store.clone(),
        "storage.test".into(),
        Default::default(),
    ));
    assert!(h.worker.files.set(svc).is_ok());

    h.worker.round(vec![]).await;
    assert!(h.provider.keys().is_empty(), "nothing sent");
    let items = h.store.list_backup_items("p").unwrap();
    assert_eq!(items.len(), 1, "its first copy is due");
    let later = items[0].1.created_unix + super::super::late_copies::LATE_AFTER_SECS;
    assert!(h.worker.report_late(later - 1).await.is_empty());
    let reported = h.worker.report_late(later).await;
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].project_id, "p");
    assert!(
        h.worker.report_late(later + 900).await.is_empty(),
        "once a day"
    );
}

/// A limit crossed is logged by the next round, once, though that round may send nothing; the
/// owner's notice then waits for a way to mail it. Expired rows go about daily.
#[tokio::test]
async fn a_round_that_sends_nothing_still_tells_of_a_limit_reached() {
    use jkbase_control::store::{LedgerOwner, LimitLevel};
    let mut h = harness().await;
    h.provider.lock_days.store(0, Ordering::SeqCst); // the wrong lock
    h.project_with_tar("p");
    let owner = LedgerOwner::Tenant("t1");
    let limit = h.store.backup_usage(owner, now_unix()).unwrap().limit;
    let generation = h.store.project_generation("p").unwrap().unwrap();
    // As a send ends: what landed is named, then its booking given back.
    let landed = |bytes| {
        let named = h.store.set_backup_named("p", &generation, bytes, 1);
        assert_eq!(named.unwrap(), Some(true));
        h.store.release_backup(owner, 0, 0, now_unix()).unwrap();
    };
    landed(limit.bytes);
    let told = report_limits(&h.store).unwrap();
    assert_eq!(told.len(), 1);
    assert_eq!(
        (told[0].from, told[0].to),
        (LimitLevel::Ok, LimitLevel::Full)
    );
    assert!(report_limits(&h.store).unwrap().is_empty(), "once");

    landed(1);
    assert_eq!(h.store.backup_alerts().unwrap().len(), 1, "back down");
    h.worker.round(vec![]).await;
    assert!(h.provider.keys().is_empty(), "nothing sent");
    assert!(
        h.store.backup_alerts().unwrap().is_empty(),
        "told by the round"
    );
    assert!(h.worker.pruned_unix.is_some());
}

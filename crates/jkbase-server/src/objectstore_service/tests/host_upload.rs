//! What the host writes for a project: an object once it is whole, by the project's own rules.

use super::*;
use futures_util::TryStreamExt;
use jkbase_common::config::SlowSet;
use jkbase_control::store::{Project, ProjectState, Store};

fn project(control: &Store, id: &str, tenant: &str) {
    let p = Project {
        id: id.into(),
        name: id.into(),
        tenant_id: Some(tenant.into()),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: Vec::new(),
        generation: None,
        offsite_backup: false,
    };
    control.create_project(&p).unwrap();
}

async fn service() -> (tempfile::TempDir, Arc<ObjectStoreService>, Store) {
    let dir = tempfile::tempdir().unwrap();
    let control = Store::open(&dir.path().join("c.redb")).unwrap();
    project(&control, "shop", "t1");
    let root = dir.path().to_path_buf();
    let gates = Default::default();
    let svc = ObjectStoreService::new(root, control.clone(), "s".into(), gates);
    svc.store_of("shop")
        .await
        .create_bucket("bkt")
        .await
        .unwrap();
    (dir, Arc::new(svc), control)
}

fn to(tenant: &str, bucket: &str) -> Target {
    Target {
        project_id: "shop".into(),
        tenant_id: tenant.into(),
        bucket: bucket.into(),
        key: "k".into(),
    }
}

async fn begin(svc: &Arc<ObjectStoreService>) -> Result<HostUpload, UploadError> {
    HostUpload::begin(svc.clone(), to("t1", "bkt"), "application/x-tar").await
}

fn refusal<T>(r: Result<T, UploadError>) -> String {
    match r {
        Err(UploadError::Refused(why)) => why,
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("not refused"),
    }
}

#[tokio::test]
async fn it_is_an_object_only_once_it_is_complete() {
    let (_d, svc, _) = service().await;
    let mut up = begin(&svc).await.unwrap();
    // Two whole parts and some more, in pieces that end elsewhere.
    let all: Vec<u8> = (0..2 * PART + 5).map(|n| (n % 251) as u8).collect();
    for piece in all.chunks(3_000_001) {
        up.write(piece).await.unwrap();
        assert!(up.buffer.capacity() <= PART, "held in memory");
    }
    up.flush().await.unwrap();
    up.flush().await.unwrap();
    assert_eq!((up.parts, up.bytes()), (3, all.len() as u64));
    assert_eq!(svc.size_of(&to("t1", "bkt")).await.unwrap(), None);
    up.complete().await.unwrap();
    let store = svc.store_of("shop").await;
    let (meta, body) = store.get_object("bkt", "k").await.unwrap();
    assert_eq!(meta.content_type, "application/x-tar");
    let is: Vec<_> = body.stream(0, meta.size).try_collect().await.unwrap();
    assert!(is.concat() == all);
}

#[tokio::test]
async fn nobody_elses_project_and_no_bucket_that_isnt_there() {
    let (_d, svc, _) = service().await;
    assert!(svc.has_bucket(&to("t1", "bkt")).await.unwrap());
    for none in ["other", "", "..", "B/b"] {
        assert!(!svc.has_bucket(&to("t1", none)).await.unwrap(), "{none}");
    }
    let theirs = svc.has_bucket(&to("t2", "bkt")).await;
    assert_eq!(refusal(theirs), "the project is gone");
    let up = HostUpload::begin(svc.clone(), to("t2", "bkt"), "x").await;
    assert_eq!(refusal(up), "the project is gone");
}

#[tokio::test]
async fn the_quotas_hold_and_a_refusal_keeps_nothing_reserved() {
    let (_d, svc, control) = service().await;
    let mut up = begin(&svc).await.unwrap();
    up.write(b"some").await.unwrap();
    let mut quota = control.get_quota("shop").unwrap();
    let max = std::mem::replace(&mut quota.storage_bytes_max, 3);
    control.set_quota("shop", &quota).unwrap();
    assert!(refusal(up.flush().await).contains("storage quota"));
    (quota.storage_bytes_max, quota.max_objects) = (max, 0);
    control.set_quota("shop", &quota).unwrap();
    up.flush().await.unwrap();
    assert!(refusal(up.complete().await).contains("as many objects"));
    let entry = svc.project_entry("shop").await.unwrap();
    assert_eq!(entry.usage.lock().unwrap().reserved_objects, 0);
    assert_eq!(svc.size_of(&to("t1", "bkt")).await.unwrap(), None);
}

/// A bucket of the slow class takes it only as far as the project may use that.
#[tokio::test]
async fn it_takes_the_buckets_class() {
    let (_d, svc, control) = service().await;
    let slow = [("bkt".to_string(), vec![String::new()])];
    let slow = SlowSet::new(slow.into()).unwrap();
    control.set_project_slow_set("shop", &slow).unwrap();
    let no = refusal(begin(&svc).await);
    assert!(no.contains("not enabled"), "{no}");
    let mut quota = control.get_quota("shop").unwrap();
    quota.slow_storage_bytes_max = 10;
    control.set_quota("shop", &quota).unwrap();
    let mut up = begin(&svc).await.unwrap();
    up.write(b"eleven more").await.unwrap();
    up.flush().await.unwrap();
    assert!(refusal(up.complete().await).contains("slow storage quota"));
    assert_eq!(svc.size_of(&to("t1", "bkt")).await.unwrap(), None);
    quota.slow_storage_bytes_max = 1 << 20;
    control.set_quota("shop", &quota).unwrap();
    let mut up = begin(&svc).await.unwrap();
    up.write(b"eleven more").await.unwrap();
    up.flush().await.unwrap();
    up.complete().await.unwrap();
    let store = svc.store_of("shop").await;
    let meta = store.head_object("bkt", "k").await.unwrap();
    assert!(!meta.storage_class.is_standard());
}

#[tokio::test]
async fn dropping_ends_the_uploads_of_that_key_alone() {
    let (_d, svc, _) = service().await;
    let store = svc.store_of("shop").await;
    let own = store.create_multipart("bkt", "other", "x", None).await;
    let own = own.unwrap();
    let mut up = begin(&svc).await.unwrap();
    up.write(b"some").await.unwrap();
    up.flush().await.unwrap();
    for _ in 0..2 {
        svc.drop_uploads(&to("t1", "bkt")).await.unwrap();
        let left = store.list_multipart_uploads("bkt").await.unwrap();
        let left: Vec<_> = left.into_iter().map(|u| u.upload_id).collect();
        assert_eq!(left, [own.as_str()]);
    }
    up.write(b"more").await.unwrap();
    assert!(refusal(up.flush().await).contains("ended its upload"));
    assert!(refusal(up.complete().await).contains("ended its upload"));
    let entry = svc.project_entry("shop").await.unwrap();
    let usage = entry.usage.lock().unwrap();
    assert_eq!((usage.reserved_bytes, usage.reserved_objects), (0, 0));
}

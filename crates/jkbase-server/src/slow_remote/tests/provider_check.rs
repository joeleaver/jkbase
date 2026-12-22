use super::*;
use crate::slow_remote::now_secs;
use crate::slow_remote::provider_check::{
    CheckReport, NEW_HOST_HOLD, ORPHAN_GRACE, ProjectStores, RESTORE_MARKER, check,
};

/// The host's stores as the wiring would open them; `broken` ones fail to open.
struct Stores {
    dir: PathBuf,
    broken: Vec<String>,
}

#[async_trait::async_trait]
impl ProjectStores for Stores {
    async fn open(&self, project_id: &str) -> anyhow::Result<Option<Arc<ObjectStore>>> {
        if self.broken.iter().any(|b| b == project_id) {
            anyhow::bail!("index unreadable");
        }
        let root = self.dir.join(project_id);
        if !root.exists() {
            return Ok(None);
        }
        Ok(Some(Arc::new(ObjectStore::open(&root)?)))
    }
}

fn stores(r: &Rig) -> Stores {
    Stores {
        dir: r.dir.join("objectstore"),
        broken: Vec::new(),
    }
}

async fn run(r: &Rig, s: &Stores) -> anyhow::Result<CheckReport> {
    check(
        &r.control,
        &r.targets,
        &r.stats,
        s,
        &r.dir.join("objectstore"),
    )
    .await
}

/// An old unknown object that would be queued, at target `use`.
fn plant_orphan(r: &Rig) -> String {
    let old = jkbase_seal::ObjectId::random().to_hex();
    r.s3[0].state().put(
        &format!("seg/{old}"),
        vec![0; 9],
        now_secs() - ORPHAN_GRACE - 60,
    );
    old
}

fn add_project(r: &Rig, id: &str) {
    r.control
        .create_project(&jkbase_control::store::Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some(TENANT.into()),
            current_version: None,
            state: jkbase_control::store::ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
}

/// Every project the control store lists is read, whoever calls: a second project's copies
/// are known, and a listed project without a store on this host is no reason to stop.
#[tokio::test]
async fn the_check_reads_every_listed_project() {
    let r = rig("check-all", 1).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.move_all().await;
    // A second project's store holding a copy at the same target, written long ago.
    add_project(&r, "other");
    let other = ObjectStore::open(r.dir.join("objectstore").join("other")).unwrap();
    let oid = jkbase_seal::ObjectId::random().to_hex();
    let id = jkbase_objectstore::new_segment_id();
    let copy = jkbase_objectstore::RemoteCopy {
        target: "use".into(),
        object_id: oid.clone(),
        version_id: String::new(),
        sealed_len: 9,
    };
    other.add_remote_pending(&id, 1, &[copy]).await.unwrap();
    r.s3[0].state().put(
        &format!("seg/{oid}"),
        vec![0; 9],
        now_secs() - ORPHAN_GRACE - 60,
    );
    add_project(&r, "no-store-here");
    let rep = run(&r, &stores(&r)).await.unwrap();
    assert_eq!((rep.orphans_queued, rep.missing), (0, 0), "{rep:?}");
    assert_eq!(rep.listed, 2);
}

/// A listed project whose store won't open fails the check before anything is queued: its
/// copies would look unknown and be deleted.
#[tokio::test]
async fn a_store_that_wont_open_fails_the_check() {
    let r = rig("check-broken", 1).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.move_all().await;
    plant_orphan(&r);
    let mut s = stores(&r);
    s.broken.push(PROJECT.into());
    assert!(run(&r, &s).await.is_err());
    assert_eq!(r.control.remote_delete_pending("use").unwrap().0, 0);
    assert_eq!(r.provider_versions(), 2);
}

/// While an index is being restored, the check doesn't run.
#[tokio::test]
async fn an_index_restore_stops_the_check() {
    let r = rig("check-restoring", 1).await;
    plant_orphan(&r);
    for name in [RESTORE_MARKER, NEW_HOST_HOLD] {
        let marker = r.dir.join("objectstore").join(name);
        std::fs::write(&marker, b"").unwrap();
        assert!(run(&r, &stores(&r)).await.is_err());
        assert_eq!(r.control.remote_delete_pending("use").unwrap().0, 0);
        std::fs::remove_file(&marker).unwrap();
    }
    assert_eq!(run(&r, &stores(&r)).await.unwrap().orphans_queued, 1);
}

/// Unknown and old: queued for deletion. Unknown and young, or not our pattern: left.
/// Everything the index names: untouched.
#[tokio::test]
async fn only_old_unknown_objects_are_queued() {
    let r = rig("check-orphans", 2).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.move_all().await;
    let old = jkbase_seal::ObjectId::random().to_hex();
    let young = jkbase_seal::ObjectId::random().to_hex();
    {
        let mut st = r.s3[0].state();
        let long_ago = now_secs() - ORPHAN_GRACE - 60;
        st.put(&format!("seg/{old}"), vec![0; 9], long_ago);
        st.put(&format!("seg/{young}"), vec![0; 9], now_secs());
        st.put("seg/0-not-ours", vec![0; 9], long_ago);
    }
    let rep = run(&r, &stores(&r)).await.unwrap();
    assert_eq!(
        (
            rep.orphans_queued,
            rep.orphans_young,
            rep.foreign,
            rep.missing
        ),
        (1, 1, 1, 0),
        "{rep:?}"
    );
    assert_eq!(r.control.remote_delete_pending("use").unwrap().0, 1);
    assert_eq!(r.control.remote_delete_pending("usw").unwrap().0, 0);
    let claimed = r
        .control
        .claim_remote_deletes("use", now_secs() + 1, 10, 60)
        .unwrap();
    assert_eq!(claimed[0].object, old);
    assert_eq!(r.read("k").await.unwrap(), b"bytes");
    assert_eq!(r.provider_versions(), 5, "the check deletes nothing itself");
}

/// A live copy the provider lacks: reported and counted. While the local segment still
/// waits, the object goes back to it; once released, the index row stays as it is.
#[tokio::test]
async fn a_missing_live_copy_is_reported_and_never_deletes_index_rows() {
    let r = rig("check-missing", 1).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.move_all().await;
    let (_, key, _) = r.live_copies().await.remove(0);
    let saved = r.s3[0].state().objects.remove(&key).unwrap();
    let rep = run(&r, &stores(&r)).await.unwrap();
    assert_eq!((rep.missing, rep.restored), (1, 1), "{rep:?}");
    assert_eq!(r.read("k").await.unwrap(), b"bytes");
    assert_eq!(r.store.next_to_move(None, 10).await.unwrap().len(), 1);

    // Moved again and released: a loss now can only be reported.
    r.move_all().await;
    let seq = r.store.index_seq().await.unwrap();
    let rel = r.release(Some(seq)).await.unwrap();
    assert_eq!(rel.freed, 1);
    let live = r.live_copies().await;
    let (_, key, _) = live[0].clone();
    r.s3[0].state().objects.remove(&key).unwrap();
    let rep = run(&r, &stores(&r)).await.unwrap();
    assert_eq!((rep.missing, rep.restored), (1, 0), "{rep:?}");
    assert_eq!(r.live_copies().await, live, "index rows untouched");
    assert_eq!(SlowStats::get(&r.stats.provider_missing), 2);
    drop(saved);
}

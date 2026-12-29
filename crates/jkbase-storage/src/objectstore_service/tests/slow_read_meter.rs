//! Slow reads charged as they cost, through the S3 front with the remote side on (a fake
//! provider): a moved object by the bytes fetched, an unmoved one by the bytes served, and a
//! read past the cap refused before anything is fetched, and a fetch a project delete cuts off
//! charged what the provider had sent.

use super::slow_tier::set_slow;
use super::*;
use crate::objectstore_service::slow::tier::SlowTier;
use crate::slow_remote::config::{SlowTargets, Target, prepare_work_dir};
use crate::slow_remote::fake_s3::FakeS3;
use crate::slow_remote::keys::MoverKeys;
use crate::slow_remote::mover::{MoverCtx, PassLimits, move_project};
use crate::slow_remote::stats::SlowStats;
use jkbase_control::backup_keys::BackupKeys;
use jkbase_seal::{HostKey, Identity};

struct Rig {
    dir: PathBuf,
    svc: Arc<ObjectStoreService>,
    app: axum::Router,
    akid: String,
    secret: String,
    keys: Arc<BackupKeys>,
    stats: Arc<SlowStats>,
    s3: FakeS3,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `proj` with a read cap of `read_max`, bucket `bkt`, the slow tier on one fake target.
async fn rig(tag: &str, read_max: u64) -> Rig {
    let dir = tmp(tag);
    let store = store_at(&dir);
    mk_project(&store, "proj", "tenant-x");
    set_slow(&store, "proj", 10_000_000, read_max);
    let a = store.create_access_key("proj", "tenant-x", "").unwrap();
    let s3 = FakeS3::start("jkb-slow-meter").await;
    let work = dir.join("work");
    prepare_work_dir(&work).unwrap();
    let targets = SlowTargets::new(
        vec![Target {
            name: "use".into(),
            client: s3.client(),
        }],
        work,
    )
    .unwrap();
    let keys = Arc::new(BackupKeys {
        host_key: HostKey::generate(),
        recovery: Identity::generate().to_public(),
    });
    let stats = Arc::new(SlowStats::default());
    let svc = Arc::new(
        ObjectStoreService::new(
            dir.join("data"),
            store,
            "storage.test".to_string(),
            Default::default(),
        )
        .with_slow_tier(Some(SlowTier {
            targets: Arc::new(targets),
            keys: Some(keys.clone()),
            stats: stats.clone(),
        })),
    );
    let app = svc.clone().into_router();
    let rig = Rig {
        dir,
        svc,
        app,
        akid: a.access_key_id,
        secret: a.secret_key,
        keys,
        stats,
        s3,
    };
    assert_eq!(
        rig.get_req(signed("PUT", "/bkt", &rig.akid, &rig.secret, ""))
            .await
            .0,
        StatusCode::OK
    );
    rig
}

impl Rig {
    async fn get_req(&self, req: Request) -> (StatusCode, String) {
        status_body(self.app.clone().oneshot(req).await.unwrap()).await
    }

    async fn put_slow(&self, key: &str, len: usize) {
        let req = super::slow_tier::put_as(
            &format!("/bkt/{key}"),
            &body(len),
            Some("STANDARD_IA"),
            &self.akid,
            &self.secret,
        );
        assert_eq!(self.get_req(req).await.0, StatusCode::OK);
    }

    /// The real mover's pass, after a backup round confirmed the project's data key.
    async fn move_all(&self) {
        let control = &self.svc.control;
        let generation = control.project_generation("proj").unwrap().unwrap();
        control
            .ensure_project_data_key(
                "proj",
                &generation,
                &self.keys.host_key,
                &self.keys.recovery,
            )
            .unwrap();
        let pending = control.pending_project_data_keys().unwrap();
        control.confirm_project_data_keys(&pending).unwrap();
        let store = self.svc.project_entry("proj").await.unwrap().store.clone();
        let tier = self.svc.slow_tier().unwrap();
        let stop = Default::default();
        let ctx = MoverCtx {
            control,
            gates: &self.svc.gates,
            targets: &tier.targets,
            stats: &tier.stats,
            limits: PassLimits::default(),
            stop: &stop,
        };
        let r = move_project(ctx, &store, "proj", Some(MoverKeys::of(&self.keys)), None)
            .await
            .unwrap();
        assert!(r.moved > 0, "{r:?}");
    }

    async fn get(&self, key: &str, range: Option<&str>) -> (StatusCode, String) {
        let mut req = signed("GET", &format!("/bkt/{key}"), &self.akid, &self.secret, "");
        if let Some(r) = range {
            req.headers_mut()
                .insert("range", HeaderValue::from_str(r).unwrap());
        }
        self.get_req(req).await
    }

    fn charged(&self) -> u64 {
        let month = jkbase_control::store::month_start_epoch(now_secs());
        self.svc
            .control
            .sum_month_to_date("proj", month)
            .unwrap()
            .slow_read_bytes
    }

    fn fetched(&self) -> u64 {
        SlowStats::get(&self.stats.fetched_bytes)
    }
}

fn body(len: usize) -> String {
    (0..len)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect()
}

/// A moved object, whole or a range in the middle of a chunk: charged exactly what the
/// provider sent (sealed chunks, tags and the chunk ends a range doesn't need), never the
/// plaintext length as well.
#[tokio::test]
async fn a_moved_object_is_charged_the_bytes_fetched() {
    let rig = rig("meter-moved", 10_000_000).await;
    let len = 200_000;
    rig.put_slow("a", len).await;
    rig.move_all().await;
    for (range, want) in [
        (None, body(len)),
        (
            Some("bytes=70000-70009"),
            body(len)[70_000..70_010].to_string(),
        ),
    ] {
        let (charged, fetched) = (rig.charged(), rig.fetched());
        let (st, got) = rig.get("a", range).await;
        assert!(st.is_success(), "{st} {got}");
        assert_eq!(got, want);
        let sent = rig.fetched() - fetched;
        assert!(
            sent > want.len() as u64,
            "sealed bytes exceed the plaintext"
        );
        assert_eq!(
            rig.charged() - charged,
            sent,
            "{range:?}: charged as fetched"
        );
    }
}

/// An object not yet moved costs no provider bytes: charged its length.
#[tokio::test]
async fn an_unmoved_object_is_charged_the_bytes_served() {
    let rig = rig("meter-local", 10_000_000).await;
    rig.put_slow("a", 5000).await;
    let (st, got) = rig.get("a", Some("bytes=100-199")).await;
    assert_eq!((st, got.len()), (StatusCode::PARTIAL_CONTENT, 100));
    assert_eq!((rig.charged(), rig.fetched()), (100, 0));
}

/// A read longer than what is left of the cap is refused with the cap's 403 before the
/// provider is asked for anything, and costs nothing; one that fits still reads.
#[tokio::test]
async fn a_read_past_the_cap_fetches_nothing() {
    let len = 100_000;
    let rig = rig("meter-cap", len as u64 - 1).await;
    rig.put_slow("a", len).await;
    rig.move_all().await;
    let (st, got) = rig.get("a", None).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{got}");
    assert!(got.contains("QuotaExceeded"), "{got}");
    assert_eq!((rig.charged(), rig.fetched()), (0, 0));
    let (st, got) = rig.get("a", Some("bytes=0-9")).await;
    assert_eq!(
        (st, got.as_str()),
        (StatusCode::PARTIAL_CONTENT, &body(len)[..10])
    );
    assert_eq!(rig.charged(), rig.fetched());
}

/// The usage API and the operator's counters see a move: its bytes moved, and its displaced
/// local segments awaiting release.
#[tokio::test]
async fn usage_and_counters_report_a_move() {
    use jkbase_control::api::ObjectStoreHooks;
    let rig = rig("meter-usage", 10_000_000).await;
    rig.put_slow("a", 5000).await;
    let before = rig.svc.slow_usage("proj").await.unwrap();
    assert_eq!(
        (before.pending_bytes, before.awaiting_release_bytes),
        (5000, 0)
    );
    rig.move_all().await;
    let after = rig.svc.slow_usage("proj").await.unwrap();
    assert_eq!(
        (
            after.moved_bytes,
            after.pending_bytes,
            after.awaiting_release_bytes
        ),
        (5000, 0, 5000),
        "{after:?}"
    );
    let stats = rig.svc.slow_tier_stats().unwrap();
    assert_eq!(
        (stats.targets, stats.keys, stats.moved_objects),
        (1, true, 1)
    );
}

/// A delete draining the project wins the race with a read whose provider fetch is mid-body:
/// the request is dropped before the fetch reports, and the bytes the provider already sent
/// (and bills) are charged all the same.
#[tokio::test]
async fn a_fetch_cut_off_by_a_delete_is_charged_what_was_sent() {
    let rig = rig("meter-cut", 10_000_000).await;
    rig.put_slow("a", 5000).await;
    rig.move_all().await;
    let sent = Arc::new(tokio::sync::Notify::new());
    const SENT: usize = 700;
    rig.s3.state().stall_get_body = Some((SENT, sent.clone()));
    let req = signed("GET", "/bkt/a", &rig.akid, &rig.secret, "");
    let get = tokio::spawn(rig.app.clone().oneshot(req));
    tokio::time::timeout(Duration::from_secs(5), sent.notified())
        .await
        .expect("the provider sent part of the body");
    // Long enough for the client to have read what was sent.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!get.is_finished(), "the fetch should be stalled mid-body");
    let drained = tokio::time::timeout(
        Duration::from_secs(5),
        rig.svc.gates.drain("proj", Duration::from_secs(5)),
    )
    .await
    .expect("drain hung")
    .expect("drain timed out");
    let (st, _) = status_body(get.await.unwrap().unwrap()).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    drop(drained);
    assert_eq!(rig.fetched(), SENT as u64, "counted as fetched");
    assert_eq!(rig.charged(), SENT as u64, "charged to the project");
}

/// Copying a moved object reads it back from the provider: charged as a GET of it is, and past
/// the cap refused unfetched, with nothing stored.
#[tokio::test]
async fn a_copy_of_a_moved_object_is_charged_as_a_read() {
    let len = 100_000;
    let rig = rig("meter-copy", 150_000).await;
    rig.put_slow("a", len).await;
    rig.move_all().await;
    let copy = |to: &str| {
        let from = [(super::copy::FROM, "/bkt/a")];
        super::copy::copy(to, &from, &[], (rig.akid.as_str(), rig.secret.as_str()))
    };
    let (st, xml) = rig.get_req(copy("/bkt/b")).await;
    assert_eq!(st, StatusCode::OK, "{xml}");
    let charged = rig.charged();
    assert!(charged >= len as u64, "{charged}");
    assert_eq!(charged, rig.fetched());
    // The copy is a standard object, as in S3, so reading it costs nothing more.
    assert_eq!(rig.get("b", None).await, (StatusCode::OK, body(len)));

    let (st, xml) = rig.get_req(copy("/bkt/c")).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{xml}");
    assert!(xml.contains("QuotaExceeded"), "{xml}");
    assert_eq!((rig.charged(), rig.fetched()), (charged, charged));
    assert_eq!(rig.get("c", None).await.0, StatusCode::NOT_FOUND);
}

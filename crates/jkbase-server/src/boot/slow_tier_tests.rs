//! The slow tier through main's own [`Wiring`] (its slow config aside: the fake provider is plain
//! http, which [`Wiring::load`] refuses): a backup config gives `AppState.backup_keys`, and the
//! started passes move a slow upload to the provider. Without one, nothing moves.

use super::*;
use crate::slow_remote::config::Target;
use crate::slow_remote::provider_check::NEW_HOST_HOLD;
use crate::slow_remote::runner::Schedule;
use crate::slow_remote::tests::fake_s3::FakeS3;
use jkbase_control::api::ObjectStoreHooks;
use jkbase_control::logstore::LogStore;
use jkbase_control::project_gate::ProjectWriteGates;
use jkbase_control::store::{Project, ProjectState, RemoteDeleteRequest, Store};
use jkbase_objectstore::{PutOptions, StorageClass};
use jkbase_seal::{HostKey, Identity};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const PROJECT: &str = "proj";
/// A project with a store and nothing slow in it.
const PLAIN: &str = "plain";

/// A backup config as an operator writes one (https endpoint: never contacted here).
fn backup_config(dir: &Path) -> std::path::PathBuf {
    let private = |p: &Path| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    let creds = dir.join("backup-s3.env");
    std::fs::write(&creds, "AWS_ACCESS_KEY_ID=AK\nAWS_SECRET_ACCESS_KEY=SK\n").unwrap();
    private(&creds);
    HostKey::create_file(&dir.join("host.key")).unwrap();
    let d = dir.display();
    let body = format!(
        "endpoint = \"https://backup.example.com\"\nregion = \"r\"\nbucket = \"b\"\n\
         credentials_file = \"{d}/backup-s3.env\"\nhost_key_file = \"{d}/host.key\"\n\
         keeper_recipient = \"{}\"\nrecovery_recipient = \"{}\"\nwork_dir = \"{d}/backup-work\"\n",
        Identity::generate().to_public(),
        Identity::generate().to_public(),
    );
    let path = dir.join("backup.toml");
    std::fs::write(&path, body).unwrap();
    private(&path);
    path
}

struct Booted {
    _dir: tempfile::TempDir,
    s3: FakeS3,
    state: AppState,
    svc: Arc<ObjectStoreService>,
    wiring: Wiring,
}

/// Boot's steps in main's order, with `backup` or without, the slow tier on a fake provider.
async fn boot(backup: bool) -> Booted {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let control = Store::open(&data.join("jkbase.redb")).unwrap();
    for id in [PROJECT, PLAIN] {
        control
            .create_project(&Project {
                id: id.into(),
                name: id.into(),
                tenant_id: Some("tenant".into()),
                current_version: None,
                state: ProjectState::Stopped,
                vm_ip: None,
                domains: Vec::new(),
                generation: None,
            })
            .unwrap();
    }
    let config = backup.then(|| backup_config(dir.path()));
    let offsite = crate::offsite::start(config.as_deref(), "jkbase.test", &control).unwrap();

    let s3 = FakeS3::start("jkb-slow-boot").await;
    let work = dir.path().join("slow-work");
    crate::slow_remote::config::prepare_work_dir(&work).unwrap();
    let targets = SlowTargets::new(
        vec![Target {
            name: "use".into(),
            client: s3.client(),
        }],
        work,
    )
    .unwrap();
    let wiring = Wiring::from_parts(offsite, Some(SlowTierConfig::from_targets(targets)));
    let svc = wiring.storage_service(
        "jkbase.test",
        data.clone(),
        &control,
        Arc::new(ProjectWriteGates::default()),
        None,
    );
    let state = AppState::new(
        control,
        LogStore::new(data.join("logs")),
        data.join("hosting"),
    );
    Booted {
        _dir: dir,
        s3,
        state,
        svc,
        wiring,
    }
}

impl Booted {
    /// Main's [`Wiring::install`]: the keys, and the passes on `schedule`.
    fn install(&mut self, schedule: Schedule, stop: &CancellationToken) -> Option<JoinSet<()>> {
        self.wiring
            .install(&mut self.state, &self.svc, schedule, stop.clone())
    }

    /// A slow upload to `proj` and a standard one to `plain`, through the service's stores.
    async fn put_slow(&self) {
        for (id, class) in [
            (PROJECT, StorageClass::StandardIa),
            (PLAIN, StorageClass::Standard),
        ] {
            std::fs::create_dir_all(self.svc.objectstore_dir().join(id)).unwrap();
            let _gate = self.svc.gates().try_enter(id).unwrap();
            let store = self.svc.pass_store(id).await.unwrap().unwrap();
            store.create_bucket("bkt").await.unwrap();
            let opts = PutOptions {
                storage_class: class,
                ..PutOptions::default()
            };
            store
                .put_object_with("bkt", "k", &b"some bytes"[..], opts)
                .await
                .unwrap();
            self.svc.close_store(store).await;
        }
    }

    /// Confirm the project's data key as a backup round would, with the keys boot installed.
    fn confirm_key(&self) {
        let keys = self
            .state
            .backup_keys
            .as_ref()
            .expect("boot installed the backup keys");
        let control = &self.state.store;
        let generation = control.project_generation(PROJECT).unwrap().unwrap();
        control
            .ensure_project_data_key(PROJECT, &generation, &keys.host_key, &keys.recovery)
            .unwrap();
        let pending = control.pending_project_data_keys().unwrap();
        control.confirm_project_data_keys(&pending).unwrap();
    }

    fn provider_objects(&self) -> usize {
        self.s3.state().objects.len()
    }
}

/// Only the mover is due within a test's life.
fn fast() -> Schedule {
    let never = Duration::from_secs(24 * 3600);
    Schedule {
        move_every: Duration::from_millis(20),
        release_every: never,
        drain_every: never,
        check_first: never,
        check_every: never,
    }
}

/// With a backup config: `AppState.backup_keys` is the backup job's, the service reads with
/// them, and the started passes move a slow upload to the provider, end to end.
#[tokio::test]
async fn with_backup_keys_the_started_tier_moves_a_slow_upload() {
    let mut b = boot(true).await;
    b.put_slow().await;
    let stop = CancellationToken::new();
    let passes = b.install(fast(), &stop);
    assert!(passes.is_some());
    assert!(
        b.state.backup_keys.is_some(),
        "boot must install the backup keys"
    );
    let tier = b.svc.slow_tier().unwrap();
    assert!(Arc::ptr_eq(
        tier.keys.as_ref().unwrap(),
        b.state.backup_keys.as_ref().unwrap()
    ));
    // The mover mints the data key pending; a backup round confirms it.
    b.confirm_key();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while SlowStats::get(&tier.stats.moved_objects) == 0 {
        assert!(tokio::time::Instant::now() < deadline, "nothing moved");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Rounds go on over both projects; one with nothing slow never gets a data key minted.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let pending = b.state.store.pending_project_data_keys().unwrap();
    assert!(pending.iter().all(|(p, _)| p != PLAIN), "{pending:?}");
    // Every pass runs under its supervisor, none restarted.
    let loops = tier.report().loops;
    for (name, l) in [
        ("mover", loops.mover),
        ("release", loops.release),
        ("drain", loops.drain),
        ("check", loops.check),
    ] {
        assert!(l.alive && l.restarts == 0, "{name}: {l:?}");
    }
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), stopped(passes))
        .await
        .expect("the passes stop on shutdown");
    assert!(!tier.report().loops.mover.alive, "stopped, not restarted");
    assert_eq!(b.provider_objects(), 1, "the copy is at the provider");
    {
        let _gate = b.svc.gates().try_enter(PROJECT).unwrap();
        let store = b.svc.pass_store(PROJECT).await.unwrap().unwrap();
        assert_eq!(
            store.next_to_move(None, 10).await.unwrap().len(),
            0,
            "moved"
        );
        b.svc.close_store(store).await;
    }
    assert_eq!(moved_objects(&b.svc).await.unwrap(), (1, 1));

    // A later boot without the slow tier's config, or without the backup keys: the moved object
    // is counted as unreadable (and logged at error), the boot goes on.
    let data = b.svc.objectstore_dir().parent().unwrap().to_path_buf();
    let offsite = std::mem::replace(&mut b.wiring, Wiring::from_parts(None, None)).into_offsite();
    for wiring in [
        Wiring::from_parts(offsite, None),
        Wiring::from_parts(None, None),
    ] {
        assert!(wiring.unreadable_why().is_some());
        let svc = wiring.storage_service(
            "jkbase.test",
            data.clone(),
            &b.state.store,
            Arc::new(ProjectWriteGates::default()),
            None,
        );
        assert_eq!(moved_objects(&svc).await.unwrap(), (1, 1));
    }
}

/// On a machine whose control store was restored, the drainer leaves the delete queue alone until
/// the operator lifts the hold: an index still to be restored may name what is in it.
#[tokio::test]
async fn a_new_hosts_hold_keeps_what_is_queued_for_deletion() {
    let mut b = boot(false).await;
    let id = jkbase_seal::ObjectId::random().to_hex();
    b.s3.state().put(&format!("seg/{id}"), vec![1; 9], 1);
    let entry = RemoteDeleteRequest {
        target: "use",
        object: &id,
        bytes: 9,
        project_id: PROJECT,
        tenant_id: None,
    };
    b.state.store.enqueue_remote_deletes(&[entry], 1).unwrap();
    let dir = b.svc.objectstore_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let hold = dir.join(NEW_HOST_HOLD);
    std::fs::write(&hold, b"").unwrap();
    let stop = CancellationToken::new();
    let draining = Schedule {
        drain_every: Duration::from_millis(20),
        ..fast()
    };
    let passes = b.install(draining, &stop);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(b.provider_objects(), 1, "held");
    std::fs::remove_file(&hold).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while b.provider_objects() > 0 {
        assert!(tokio::time::Instant::now() < deadline, "never drained");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stop.cancel();
    stopped(passes).await;
}

/// Without a backup config: no keys, no reader, and the passes start but move nothing (and
/// nothing moved is counted unreadable).
#[tokio::test]
async fn without_backup_keys_nothing_moves() {
    let mut b = boot(false).await;
    b.put_slow().await;
    let stop = CancellationToken::new();
    let passes = b.install(fast(), &stop);
    assert!(passes.is_some(), "draining and the check still run");
    assert!(b.state.backup_keys.is_none());
    assert!(b.svc.slow_tier().unwrap().keys.is_none());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b.provider_objects(), 0);
    assert_eq!(moved_objects(&b.svc).await.unwrap(), (0, 0));
    let loops = b.svc.slow_tier().unwrap().report().loops;
    assert!(!loops.mover.alive && !loops.release.alive, "{loops:?}");
    assert!(loops.drain.alive && loops.check.alive, "{loops:?}");
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(5), stopped(passes))
        .await
        .unwrap();
    let _gate = b.svc.gates().try_enter(PROJECT).unwrap();
    let store = b.svc.pass_store(PROJECT).await.unwrap().unwrap();
    assert_eq!(
        store.next_to_move(None, 10).await.unwrap().len(),
        1,
        "still local"
    );
}

/// The owner is told whether backups are on by what the service says once boot has installed it.
#[tokio::test]
async fn the_owner_is_told_backups_are_on_only_with_their_config() {
    for backup in [true, false] {
        let mut b = boot(backup).await;
        let told = b.svc.backup_files(PROJECT).await.unwrap();
        assert!(told.is_none(), "not before the job has the service");
        let stop = CancellationToken::new();
        let passes = b.install(fast(), &stop);
        let told = b.svc.backup_files(PROJECT).await.unwrap();
        assert_eq!(told.is_some(), backup);
        // What the operator's list goes by.
        assert_eq!(b.state.backup_board.is_some(), backup);
        stop.cancel();
        stopped(passes).await;
    }
}

/// No slow-tier config: the service has no tier and no passes start.
#[tokio::test]
async fn without_a_slow_tier_config_nothing_starts() {
    let mut b = boot(true).await;
    let offsite = std::mem::replace(&mut b.wiring, Wiring::from_parts(None, None)).into_offsite();
    b.wiring = Wiring::from_parts(offsite, None);
    b.svc = b.wiring.storage_service(
        "jkbase.test",
        b.svc.objectstore_dir().parent().unwrap().to_path_buf(),
        &b.state.store,
        Arc::new(ProjectWriteGates::default()),
        None,
    );
    assert!(b.svc.slow_tier().is_none());
    assert!(b.install(fast(), &CancellationToken::new()).is_none());
    assert!(
        b.state.backup_keys.is_some(),
        "the backups' keys are installed all the same"
    );
}

/// A pass that panicked (here, before shutdown) is drained by [`stopped`], which returns
/// normally: an unwind there on the upgrade path would SIGKILL every tenant VM.
#[tokio::test]
async fn stopped_returns_when_a_pass_panicked() {
    let mut set = JoinSet::new();
    set.spawn(async { panic!("a pass blew up days ago") });
    let stop = CancellationToken::new();
    let s = stop.clone();
    set.spawn(async move { s.cancelled().await });
    tokio::task::yield_now().await;
    stop.cancel();
    let run = tokio::spawn(stopped(Some(set)));
    let res = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("stopped returns");
    assert!(res.is_ok(), "stopped must not re-raise a pass's panic");
}

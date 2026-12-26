//! An upgrade by the keeper, with real files and a mail server that does as it is told. Whatever
//! happens on the way, the project has the old version with its disk, or the proven new one.

use super::super::keeper::tests::{Rig, rig};
use super::super::places::disk_mib;
use super::super::versions::Versions;
use super::*;
use crate::layer_plan::{mail_facts_of, mail_layer_store, newer_mail_layers, write_mail_image};
use crate::platform::{PlatformState, VmLifecycle};
use jkbase_control::store::{PlaneState, QuotaLimits, UpgradeBegin, UpgradeStep};
use jkbase_mail_admin::Holds;
use std::os::unix::fs::FileExt;
use tokio::sync::{Mutex, Notify};

const OLD: &[u8] = b"the old version's";
const NEW: &[u8] = b"the new version's";

/// What the mail server of `shop` does.
#[derive(Default)]
struct Fake {
    /// Nothing goes on once it is here.
    stops_at: Option<Reached>,
    is_there: Notify,
    /// The new version doesn't come up, or doesn't pass its checks.
    no_start: bool,
    wrong: bool,
    /// The versions that were started, in turn.
    started: SyncMutex<Vec<&'static str>>,
}

fn write(disk: &Path, what: &[u8]) {
    let disk = std::fs::OpenOptions::new().write(true).open(disk).unwrap();
    disk.write_all_at(what, 4096).unwrap();
}

fn read(disk: &Path) -> Vec<u8> {
    let mut is = vec![0; OLD.len()];
    let disk = std::fs::File::open(disk).unwrap();
    disk.read_exact_at(&mut is, 4096).unwrap();
    is
}

#[async_trait::async_trait]
impl Versions for Fake {
    async fn start(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()> {
        let (store, dir) = k.store_and_dir().await;
        store.mail_vm_may_run("shop")?;
        let kept = Kept::of(&dir, "shop");
        let facts = mail_facts_of(&kept.image)?.unwrap();
        assert_eq!(facts, k.about.facts(&store, plane)?, "its secret");
        let is_new = newer_mail_layers(&dir.join("baselayers"), &kept.image)?.is_none();
        self.started
            .lock()
            .unwrap()
            .push(["old", "new"][usize::from(is_new)]);
        if is_new {
            assert_eq!(read(&kept.copy), OLD, "there is a way back");
            write(&kept.disk, NEW);
        }
        ensure!(!(is_new && self.no_start), "no answer");
        let mut plat = k.platform.lock().await;
        plat.vm_states
            .insert("shop.mail".into(), VmLifecycle::Running);
        Ok(())
    }

    async fn holds(&self, _: &Keeper, plane: &MailboxPlane) -> Result<Holds> {
        assert_eq!(plane.state, PlaneState::Upgrading);
        Ok(Holds::default())
    }

    async fn check(&self, _: &Keeper, _: &MailboxPlane, _: &Holds) -> Result<()> {
        ensure!(!self.wrong, "an account is missing");
        Ok(())
    }

    async fn reached(&self, at: Reached) {
        if self.stops_at == Some(at) {
            self.is_there.notify_one();
            std::future::pending().await
        }
    }
}

const ALL: [Reached; 10] = [
    Reached::Cleared,
    Reached::BaselineRead,
    Reached::CopyOnRecord,
    Reached::Stopped,
    Reached::CopyWhole,
    Reached::TryOnRecord,
    Reached::NewImage,
    Reached::NewVersionUp,
    Reached::Checked,
    Reached::Proven,
];

fn quota(r: &Rig, storage_bytes_max: u64) {
    let limits = QuotaLimits {
        storage_bytes_max,
        ..r.store.get_quota("shop").unwrap()
    };
    r.store.set_quota("shop", &limits).unwrap();
}

/// `shop` serves with an old version, the store of layers has a new one, and its upgrade was begun.
async fn begun(fake: Fake) -> (Rig, Kept, Arc<Fake>) {
    let mut r = rig();
    r.on().await;
    quota(&r, 4 << 30);
    let k = Kept::of(r.dir.path(), "shop");
    write(&k.disk, OLD);
    let layers = r.dir.path().join("baselayers");
    mail_layer_store(&layers, b"base", Some(b"one"), true);
    let facts = r.keeper.about.facts(&r.store, &r.plane()).unwrap();
    write_mail_image(&layers, &facts, &k.image).unwrap();
    mail_layer_store(&layers, b"base", Some(b"two"), true);
    let begun = r.store.begin_mail_upgrade("shop", false, 1).unwrap();
    assert!(matches!(begun, UpgradeBegin::Begun(_)));
    let fake = Arc::new(fake);
    Arc::get_mut(&mut r.keeper).unwrap().versions = fake.clone();
    (r, k, fake)
}

fn at(stops_at: Reached) -> Fake {
    Fake {
        stops_at: Some(stops_at),
        ..Fake::default()
    }
}

/// The upgrade is as far as `stops_at` and waits there.
async fn halted(stops_at: Reached) -> (Rig, Kept, tokio::task::JoinSet<()>) {
    let (r, k, fake) = begun(at(stops_at)).await;
    let steps = r.keeper.round(true).await;
    fake.is_there.notified().await;
    (r, k, steps)
}

/// The next server on the same directory. Its VMs are gone, as after a reboot.
fn next_server(r: &mut Rig) -> Arc<Fake> {
    let mut plat = PlatformState::for_test(r.dir.path(), r.store.clone());
    plat.data_disk = Arc::new(crate::data_disk::DisksByRole::open(r.dir.path()).unwrap());
    let about = r.keeper.about.clone();
    let mut keeper = Keeper::for_test(Arc::new(Mutex::new(plat)), r.dir.path(), about);
    let fake = Arc::new(Fake::default());
    Arc::get_mut(&mut keeper).unwrap().versions = fake.clone();
    r.keeper = keeper;
    fake
}

fn is_new(r: &Rig, k: &Kept) -> bool {
    let new = newer_mail_layers(&r.dir.path().join("baselayers"), &k.image);
    new.unwrap().is_none()
}

fn step(r: &Rig) -> UpgradeStep {
    r.plane().upgrade.unwrap().step
}

#[track_caller]
fn went_back(r: &Rig, k: &Kept) {
    assert_eq!(read(&k.disk), OLD);
    assert!(!is_new(r, k), "the old layers");
    for left in [&k.copy, &k.part, &k.old_image, &k.proven] {
        assert!(!left.exists(), "{left:?}");
    }
    assert_eq!(step(r), UpgradeStep::WentBack);
    assert_eq!(r.plane().state, PlaneState::Starting);
}

#[track_caller]
fn went_well(r: &Rig, k: &Kept) {
    assert_eq!(read(&k.disk), NEW);
    assert!(is_new(r, k) && k.proven.exists());
    assert_eq!(read(&k.copy), OLD);
    assert!(k.old_image.exists() && !k.part.exists());
    assert_eq!(step(r), UpgradeStep::Kept);
    assert_eq!(r.plane().state, PlaneState::On);
}

#[tokio::test]
async fn a_good_upgrade_serves_with_the_new_version_and_keeps_the_old_disk() {
    let (r, k, fake) = begun(Fake::default()).await;
    let secret = |r: &Rig| {
        let mbx_id = r.plane().mbx_id;
        let s = r.store.mail_management_secret("shop", &mbx_id).unwrap();
        s.expose().to_string()
    };
    let before = secret(&r);
    let blog = r.dir.path().join("mail/data-disks/blog.mail.img");
    std::fs::write(&blog, OLD).unwrap();
    r.round(true).await;
    went_well(&r, &k);
    assert_ne!(secret(&r), before);
    assert_eq!(*fake.started.lock().unwrap(), ["old", "new"]);
    assert_eq!(r.vm().await, Some(VmLifecycle::Running));
    assert_eq!(std::fs::read(&blog).unwrap(), OLD, "another project's");
    // And once more: the copy is given up, and there is nothing newer.
    r.store.begin_mail_upgrade("shop", true, 2).unwrap();
    r.round(true).await;
    assert!(r.plane().upgrade.unwrap().why.unwrap().contains("newest"));
    assert_eq!(read(&k.disk), NEW, "never the one before that");
    assert!(is_new(&r, &k) && !k.copy.exists());
}

/// The old version isn't started if it runs.
#[tokio::test]
async fn one_that_runs_is_asked_as_it_is() {
    let (r, k, fake) = begun(Fake::default()).await;
    r.keeper
        .platform
        .lock()
        .await
        .vm_incarnations
        .commit("shop.mail");
    r.round(true).await;
    went_well(&r, &k);
    assert_eq!(*fake.started.lock().unwrap(), ["new"]);
}

#[tokio::test]
async fn a_version_that_fails_never_serves() {
    for (no_start, wrong, why) in [(true, false, "no answer"), (false, true, "missing")] {
        let fake = Fake {
            no_start,
            wrong,
            ..Fake::default()
        };
        let (r, k, fake) = begun(fake).await;
        r.round(true).await;
        went_back(&r, &k);
        assert_eq!(r.vm().await, None, "the unproven one is down");
        let said = r.plane().upgrade.unwrap().why.unwrap();
        assert!(said.contains(why), "{said}");
        assert_eq!(*fake.started.lock().unwrap(), ["old", "new"]);
        // It isn't tried again by itself.
        assert!(!r.plane().in_upgrade());
    }
}

/// The server is killed there, and the next one finds what it left.
#[tokio::test]
async fn killed_anywhere_it_ends_on_one_version_or_the_other() {
    for at in ALL {
        let (mut r, k, mut steps) = halted(at).await;
        assert_ne!(r.plane().state, PlaneState::On, "{at:?}: not proven");
        steps.shutdown().await;
        let fake = next_server(&mut r);
        r.round(true).await;
        match at {
            // Nothing was changed yet: the next one does it all.
            Reached::Cleared | Reached::BaselineRead => {
                went_well(&r, &k);
                assert_eq!(*fake.started.lock().unwrap(), ["old", "new"], "{at:?}");
            }
            Reached::Proven => {
                assert_eq!(read(&k.disk), NEW);
                assert!(is_new(&r, &k) && !k.copy.exists());
                assert!(!r.plane().in_upgrade());
                assert_eq!(r.plane().state, PlaneState::Starting);
            }
            _ => {
                went_back(&r, &k);
                assert!(fake.started.lock().unwrap().is_empty());
            }
        }
        assert!(r.store.mail_vm_may_run("shop").is_ok(), "{at:?}");
    }
}

/// Deleted or revoked in the middle: the step ends by itself, and the next one does as usual.
#[tokio::test(start_paused = true)]
async fn a_deletion_or_revocation_isnt_held_up() {
    for at in ALL {
        let (r, k, mut steps) = halted(at).await;
        r.store.delete_mailbox_plane("shop", 2).unwrap();
        while steps.join_next().await.is_some() {}
        r.round(true).await;
        for left in [&k.disk, &k.image, &k.copy, &k.part, &k.old_image, &k.proven] {
            assert!(!left.exists(), "{at:?}: {left:?}");
        }
        assert!(r.store.mail_vms_to_remove().unwrap().is_empty(), "{at:?}");

        let (r, k, mut steps) = halted(at).await;
        r.store.revoke_mail("shop", "", 2).unwrap();
        while steps.join_next().await.is_some() {}
        r.round(true).await; // its memory
        r.round(true).await;
        assert_eq!(r.plane().state, PlaneState::Revoked, "{at:?}");
        assert!(!r.plane().in_upgrade(), "{at:?}");
        assert_eq!(r.vm().await, None);
        let new = at == Reached::Proven;
        assert_eq!(read(&k.disk), if new { NEW } else { OLD }, "{at:?}");
        assert_eq!(is_new(&r, &k), new, "{at:?}");
    }
}

/// Before anything of the old version is touched.
#[tokio::test]
async fn it_is_refused_without_a_new_version_or_room() {
    // The disk is of 512 MiB; beside it and the image a copy of it doesn't fit in this.
    type Refuse = fn(&Rig);
    let refusals: [(&str, Refuse); 4] = [
        ("quota", |r| quota(r, 1 << 30)),
        ("not enough room", |r| {
            // Another project's disk was promised more than any host has.
            let disk = r.dir.path().join("mail/data-disks/blog.mail.img");
            std::fs::File::create(disk)
                .unwrap()
                .set_len(1 << 43)
                .unwrap();
        }),
        ("newest", |r| {
            let layers = r.dir.path().join("baselayers");
            mail_layer_store(&layers, b"base", Some(b"one"), true);
        }),
        ("bandwidth", |r| r.block(true)),
    ];
    for (why, refuse) in refusals {
        let (r, k, fake) = begun(Fake::default()).await;
        refuse(&r);
        let inode_before = inode(&k.disk).unwrap();
        r.round(true).await;
        let said = r.plane().upgrade.unwrap().why.unwrap();
        assert!(said.contains(why), "{said}");
        assert!(fake.started.lock().unwrap().is_empty(), "{why}");
        assert_eq!(inode(&k.disk).unwrap(), inode_before);
        assert_eq!(read(&k.disk), OLD);
        assert_eq!(step(&r), UpgradeStep::WentBack);
    }
}

/// It fits to the byte.
#[tokio::test]
async fn a_copy_that_just_fits_is_made() {
    for (short, fits) in [(0, true), (1, false)] {
        let (r, k, _) = begun(Fake::default()).await;
        let has = storage::project_reserved_bytes(r.dir.path(), "shop");
        let disk = std::fs::metadata(&k.disk).unwrap().len();
        quota(&r, has + disk - short);
        r.round(true).await;
        assert_eq!(k.copy.exists(), fits);
    }
}

/// What an upgrade before it left says nothing of this one.
#[tokio::test]
async fn what_an_earlier_upgrade_left_is_gone_first() {
    let (r, k, mut steps) = {
        let (r, k, fake) = begun(at(Reached::Cleared)).await;
        for left in [&k.copy, &k.part, &k.old_image, &k.proven] {
            std::fs::write(left, b"earlier").unwrap();
        }
        let steps = r.keeper.round(true).await;
        fake.is_there.notified().await;
        (r, k, steps)
    };
    for left in [&k.copy, &k.part, &k.old_image, &k.proven] {
        assert!(!left.exists(), "{left:?}");
    }
    assert_eq!(step(&r), UpgradeStep::Asked);
    steps.shutdown().await;
}

/// With the disk missing, the copy that is there is the last of the mail.
#[tokio::test]
async fn no_copy_is_deleted_when_the_disk_is_missing() {
    let (r, k, _) = begun(Fake::default()).await;
    std::fs::rename(&k.disk, &k.copy).unwrap();
    r.round(true).await;
    assert_eq!(read(&k.copy), OLD);
    assert_eq!(r.plane().state, PlaneState::Failed);
    assert_eq!(disk_mib(r.dir.path(), "shop").unwrap(), None);
}

/// The VM may run on: no byte of its disk is copied, and the old version stays on record.
#[tokio::test]
async fn nothing_is_copied_before_the_vm_is_proven_over() {
    let (r, k, _) = begun(Fake::default()).await;
    let disk = Arc::new(crate::mail_vm::unproven_tests::Disk::default());
    disk.pinned.lock().unwrap().insert("shop.mail".into());
    disk.stuck.store(true, Ordering::SeqCst);
    r.keeper.platform.lock().await.data_disk = disk;
    r.round(true).await;
    assert!(!k.copy.exists() && !k.part.exists());
    assert_eq!(read(&k.disk), OLD);
    assert_eq!(step(&r), UpgradeStep::Back);
    assert!(r.store.mail_vm_may_run("shop").is_err());
}

/// Nobody waits for the copy any more, and its thread hasn't begun: the VM's lock is held until it is
/// through, and then no whole copy is there.
#[test]
fn the_lock_is_held_until_the_last_write() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (r, k, _) = begun(Fake::default()).await;
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let busy = spawn_blocking(move || wait.recv());
        let vm = stop::lock(&r.keeper.platform, "shop").await.unwrap();
        let kept = Arc::new(Kept::of(r.dir.path(), "shop"));
        let copying = copy(kept, vm);
        let soon = tokio::time::timeout(Duration::from_millis(20), copying).await;
        assert!(soon.is_err());
        let lock = stop::lock(&r.keeper.platform, "shop");
        tokio::pin!(lock);
        let early = tokio::time::timeout(Duration::from_millis(20), &mut lock).await;
        assert!(early.is_err(), "the copy may still write");
        go.send(()).unwrap();
        busy.await.unwrap().unwrap();
        lock.await.unwrap();
        assert!(!k.copy.exists());
        assert_eq!(read(&k.disk), OLD);
    });
}

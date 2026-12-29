//! An upgrade by the keeper, with real files and a mail server that does as it is told. Whatever
//! happens on the way, the project has the old version with its disk, or the proven new one.

use super::super::keeper::tests::{Rig, rig};
use super::super::places::disk_mib;
use super::super::upgrade::tests::{copied_asleep, copy_is_over};
use super::super::versions::Versions;
use super::*;
use crate::layer_plan::{
    mail_facts_of, mail_image_from_store, mail_layer_store, mail_plan, mail_plan_of,
    newer_mail_layers,
};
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
    /// The old version doesn't say what it holds; and its VM ends over it.
    silent: bool,
    dies: bool,
    /// A client gets in when it was asked what it holds.
    lets_in: bool,
    late: SyncMutex<Option<jkbase_proxy::mail_ports::sessions::MailSession>>,
    /// The old version's disk is larger once it has started.
    grows_to: Option<u64>,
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

/// The VM of `shop` is up.
async fn runs(k: &Keeper) {
    let mut plat = k.platform.lock().await;
    plat.vm_states
        .insert("shop.mail".into(), VmLifecycle::Running);
    plat.vm_incarnations.commit("shop.mail");
}

#[async_trait::async_trait]
impl Versions for Fake {
    async fn start(&self, k: &Keeper, plane: &MailboxPlane) -> Result<()> {
        let (store, dir) = k.store_and_dir().await;
        store.mail_vm_may_run("shop")?;
        let kept = Kept::of(&dir, "shop");
        let facts = mail_facts_of(&kept.image)?.unwrap();
        let plan = mail_plan_of(&kept.image)?.unwrap();
        assert_eq!(
            facts,
            k.about.facts(&store, plane, &plan, None)?,
            "its secret"
        );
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
        if let Some(len) = self.grows_to.filter(|_| !is_new) {
            let disk = std::fs::OpenOptions::new().write(true).open(&kept.disk);
            disk.unwrap().set_len(len).unwrap();
        }
        runs(k).await;
        Ok(())
    }

    async fn holds(&self, k: &Keeper, plane: &MailboxPlane) -> Result<Holds> {
        assert_eq!(plane.state, PlaneState::Upgrading);
        if self.dies {
            k.platform.lock().await.vm_states.clear();
        }
        if self.lets_in {
            let from = "192.0.2.78:4000".parse().unwrap();
            let late = k.sessions.open("shop.mail", from, 9, 9).ok();
            *self.late.lock().unwrap() = late;
        }
        ensure!(!self.silent && !self.dies, "it says nothing");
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
    let plan = mail_plan(&layers, &k.image, false).unwrap();
    let facts = r
        .keeper
        .about
        .facts(&r.store, &r.plane(), &plan, None)
        .unwrap();
    mail_image_from_store(&layers, &facts, &k.image).unwrap();
    mail_layer_store(&layers, b"base", Some(b"two"), true);
    let begun = r.store.begin_mail_upgrade(&r.plane(), false, 1).unwrap();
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
    let record = r.plane().upgrade.unwrap();
    assert_eq!(record.step, UpgradeStep::WentBack);
    assert!(!record.refused && !record.new_stays);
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

/// It was refused: the version that served does so on, undisturbed. Returns why.
async fn serves_on(r: &Rig, k: &Kept, disk: &[u8]) -> String {
    assert_eq!(read(&k.disk), disk);
    for left in [&k.copy, &k.part, &k.old_image] {
        assert!(!left.exists(), "{left:?}");
    }
    assert_eq!(step(r), UpgradeStep::WentBack);
    assert_eq!(r.plane().state, PlaneState::On);
    assert_eq!(r.vm().await, Some(VmLifecycle::Running));
    r.plane().upgrade.unwrap().why.unwrap()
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
    r.store.begin_mail_upgrade(&r.plane(), true, 2).unwrap();
    r.round(true).await;
    let why = serves_on(&r, &k, NEW).await;
    assert!(why.contains("newest"), "{why}");
    assert!(is_new(&r, &k), "never the one before that");
    assert!(k.proven.exists(), "it still is");
    assert_eq!(*fake.started.lock().unwrap(), ["old", "new"]);
}

/// What the operator's command asks before it begins one.
#[tokio::test]
async fn it_knows_who_has_the_newest_version() {
    use jkbase_control::api::MailVersions;
    let (r, k, _) = begun(Fake::default()).await;
    assert!(!r.keeper.has_newest("shop").await.unwrap());
    r.round(true).await;
    went_well(&r, &k);
    assert!(r.keeper.has_newest("shop").await.unwrap());
    std::fs::remove_file(&k.image).unwrap();
    assert!(r.keeper.has_newest("shop").await.is_err(), "no guess");
}

/// The old version isn't started if it runs.
#[tokio::test]
async fn one_that_runs_is_asked_as_it_is() {
    let (r, k, fake) = begun(Fake::default()).await;
    runs(&r.keeper).await;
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

/// Killed between two of the steps a test can stop at: what the kill leaves is there in part.
#[tokio::test]
async fn killed_in_the_middle_of_a_file_it_goes_back() {
    type Leaves = fn(&Kept);
    let killed: [(Reached, Leaves); 4] = [
        (Reached::Stopped, |k| {
            std::fs::write(&k.part, b"some of it").unwrap()
        }),
        // Whole, and its inode not yet on record.
        (Reached::Stopped, |k| {
            std::fs::copy(&k.disk, &k.copy).map(drop).unwrap()
        }),
        (Reached::TryOnRecord, |k| {
            std::fs::hard_link(&k.image, &k.old_image).unwrap()
        }),
        // The new version wrote, and never came up.
        (Reached::NewImage, |k| write(&k.disk, NEW)),
    ];
    for (at, leaves) in killed {
        let (mut r, k, mut steps) = halted(at).await;
        steps.shutdown().await;
        leaves(&k);
        next_server(&mut r);
        r.round(true).await;
        went_back(&r, &k);
    }
}

async fn ends_by_itself(steps: &mut tokio::task::JoinSet<()>) {
    let soon = tokio::time::timeout(2 * STILL_OURS, async {
        while steps.join_next().await.is_some() {}
    });
    soon.await.expect("held up");
}

/// A client's session ends before the server is asked what it holds, and one that got in on the way
/// before the VM is stopped.
#[tokio::test]
async fn no_client_is_there_while_it_is_upgraded() {
    let from = "192.0.2.77:4000".parse().unwrap();
    for (at, comes_first) in [(Reached::BaselineRead, true), (Reached::Stopped, false)] {
        let (r, _, fake) = begun(Fake {
            lets_in: !comes_first,
            ..self::at(at)
        })
        .await;
        let open = || {
            r.keeper
                .sessions
                .open("shop.mail", from, 9, 9)
                .ok()
                .unwrap()
        };
        let first = open();
        let mut steps = r.keeper.round(true).await;
        fake.is_there.notified().await;
        assert!(first.cut.is_cancelled(), "{at:?}");
        if !comes_first {
            assert!(
                fake.late
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .cut
                    .is_cancelled()
            );
        }
        steps.shutdown().await;
    }
}

/// Deleted or revoked in the middle: the step ends by itself, and the next one does as usual.
#[tokio::test(start_paused = true)]
async fn a_deletion_or_revocation_isnt_held_up() {
    for at in ALL {
        let (r, k, mut steps) = halted(at).await;
        r.store.delete_mailbox_plane("shop", 2).unwrap();
        ends_by_itself(&mut steps).await;
        r.round(true).await;
        for left in [&k.disk, &k.image, &k.copy, &k.part, &k.old_image, &k.proven] {
            assert!(!left.exists(), "{at:?}: {left:?}");
        }
        assert!(r.store.mail_vms_to_remove().unwrap().is_empty(), "{at:?}");

        let (r, k, mut steps) = halted(at).await;
        r.store.revoke_mail("shop", "", 2).unwrap();
        ends_by_itself(&mut steps).await;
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

/// The old version isn't even restarted, and what is said of its disk stays. Only the copy that was
/// given up is gone, for no record names it any more.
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
        runs(&r.keeper).await;
        let up = |r: &Rig| {
            let platform = r.keeper.platform.clone();
            async move { platform.lock().await.vm_incarnations.current("shop.mail") }
        };
        for left in [&k.copy, &k.part, &k.old_image, &k.proven] {
            std::fs::write(left, b"earlier").unwrap();
        }
        refuse(&r);
        let from = "192.0.2.77:4000".parse().unwrap();
        let session = r.keeper.sessions.open("shop.mail", from, 9, 9);
        let session = session.ok().unwrap();
        let before = (inode(&k.disk).unwrap(), inode(&k.image).unwrap());
        let was_up = up(&r).await;
        r.round(true).await;
        let said = serves_on(&r, &k, OLD).await;
        assert!(said.contains(why), "{said}");
        assert!(fake.started.lock().unwrap().is_empty(), "{why}");
        let after = (inode(&k.disk).unwrap(), inode(&k.image).unwrap());
        assert_eq!(after, before);
        assert_eq!(up(&r).await, was_up, "{why}: the same start of its VM");
        assert!(k.proven.exists(), "{why}");
        assert!(!session.cut.is_cancelled(), "{why}: its clients stay");
    }
}

/// Nothing was changed: one that runs does so on, one that went down starts again as ever.
#[tokio::test]
async fn one_that_doesnt_say_what_it_holds_isnt_upgraded() {
    for dies in [false, true] {
        let fake = Fake {
            silent: !dies,
            dies,
            ..Fake::default()
        };
        let (r, k, fake) = begun(fake).await;
        runs(&r.keeper).await;
        r.round(true).await;
        match dies {
            true => went_back(&r, &k),
            false => assert!(serves_on(&r, &k, OLD).await.contains("says nothing")),
        }
        assert!(fake.started.lock().unwrap().is_empty());
    }
}

/// The disk is said to be proven by the upgrade before: this one, which ended before its copy, isn't
/// told as one whose new version stays.
#[tokio::test]
async fn what_an_earlier_upgrade_proved_isnt_this_ones() {
    let dies = Fake {
        dies: true,
        ..Fake::default()
    };
    let (r, k, _) = begun(dies).await;
    std::fs::write(&k.proven, b"").unwrap();
    runs(&r.keeper).await;
    r.round(true).await;
    let revoked = begun(Fake::default()).await;
    std::fs::write(&revoked.1.proven, b"").unwrap();
    revoked.0.store.revoke_mail("shop", "", 2).unwrap();
    revoked.0.round(true).await;
    revoked.0.round(true).await;
    for (r, k) in [(r, k), (revoked.0, revoked.1)] {
        let record = r.plane().upgrade.unwrap();
        assert_eq!(record.step, UpgradeStep::WentBack);
        assert!(!record.new_stays && !record.why.unwrap().contains("stays"));
        assert!(!is_new(&r, &k) && k.proven.exists());
    }
}

/// Its disk grew at the start that the upgrade itself had to make.
#[tokio::test]
async fn the_room_is_asked_for_the_disk_that_is_copied() {
    let fake = Fake {
        grows_to: Some(3 << 30),
        ..Fake::default()
    };
    let (r, k, fake) = begun(fake).await;
    r.round(true).await;
    assert!(serves_on(&r, &k, OLD).await.contains("quota"));
    assert_eq!(*fake.started.lock().unwrap(), ["old"]);
}

/// It fits to the byte.
#[tokio::test]
async fn a_copy_that_just_fits_is_made() {
    for (short, fits) in [(0, true), (1, false)] {
        let (r, k, _) = begun(Fake::default()).await;
        let has = storage::project_reserved_bytes(r.dir.path(), "shop");
        let len = |file: &Path| std::fs::metadata(file).unwrap().len();
        quota(&r, has + len(&k.disk) + len(&k.image) - short);
        r.round(true).await;
        assert_eq!(k.copy.exists(), fits);
    }
}

/// What an upgrade before it left says nothing of this one.
#[tokio::test]
async fn what_an_earlier_upgrade_left_is_gone_first() {
    let (r, k, fake) = begun(at(Reached::CopyOnRecord)).await;
    for left in [&k.copy, &k.part, &k.old_image, &k.proven] {
        std::fs::write(left, b"earlier").unwrap();
    }
    let mut steps = r.keeper.round(true).await;
    fake.is_there.notified().await;
    for left in [&k.copy, &k.part, &k.old_image, &k.proven] {
        assert!(!left.exists(), "{left:?}");
    }
    assert_eq!(step(&r), UpgradeStep::Copying);
    steps.shutdown().await;
}

/// A copy may take long, and no other project's start or end waits for it.
#[tokio::test]
async fn it_takes_no_place_for_a_start_or_an_end() {
    let free = |r: &Rig| {
        let (boots, ends) = (&r.keeper.boots, &r.keeper.ends);
        (boots.available_permits(), ends.available_permits())
    };
    let (idle, ..) = begun(Fake::default()).await;
    let (r, _, mut steps) = halted(Reached::Stopped).await;
    assert_eq!(free(&r), free(&idle));
    steps.shutdown().await;
}

/// The host hears of the copy before its file is there.
#[tokio::test]
async fn its_room_is_held_until_the_copy_is_there() {
    let (r, _, mut steps) = halted(Reached::Stopped).await;
    let held = |r: &Rig| r.keeper.room.holds_a_copy_of("shop");
    assert!(held(&r));
    steps.shutdown().await;
    assert!(!held(&r));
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

/// Runs `work` with the lock of `shop`'s VM. Nobody waits for it any more, and its work on files
/// hasn't begun: the lock is held until that is through.
pub(in crate::mail_vm) fn holds_the_lock_to_its_end(
    work: impl AsyncFnOnce(&Rig, Arc<Kept>, VmGuard),
) -> (Rig, Kept) {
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
        let working = work(&r, kept, vm);
        let soon = tokio::time::timeout(Duration::from_millis(50), working).await;
        assert!(soon.is_err());
        {
            let lock = stop::lock(&r.keeper.platform, "shop");
            tokio::pin!(lock);
            let early = tokio::time::timeout(Duration::from_millis(50), &mut lock).await;
            assert!(early.is_err(), "it may still write");
            go.send(()).unwrap();
            busy.await.unwrap().unwrap();
            lock.await.unwrap();
        }
        (r, k)
    })
}

/// And then no whole copy is there.
#[test]
fn a_copy_nobody_waits_for_holds_the_lock_and_is_none() {
    let (_r, k) = holds_the_lock_to_its_end(async |_, kept, vm| drop(copy(kept, vm).await));
    assert!(!k.copy.exists());
    assert_eq!(read(&k.disk), OLD);
}

#[test]
fn a_disk_is_called_proven_under_the_lock() {
    holds_the_lock_to_its_end(async |r, kept, vm| {
        drop(prove(kept, r.dir.path(), &r.plane(), vm).await);
    });
}

/// Its project was deleted, and all of it removed, just before.
#[tokio::test]
async fn nothing_is_called_proven_that_is_gone() {
    let (r, k, _) = begun(Fake::default()).await;
    places::unclaim(r.dir.path(), "shop").unwrap();
    let vm = stop::lock(&r.keeper.platform, "shop").await.unwrap();
    let proven = k.proven.clone();
    let said = prove(Arc::new(k), r.dir.path(), &r.plane(), vm).await;
    assert!(said.is_err() && !proven.exists());
}

/// Or the kept copy would lack what is still on its way to the image.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs root, loops and device-mapper; TMPDIR on a real disk"]
async fn an_upgrade_ends_the_disks_copy_before_it_copies_it() {
    let (r, k, fake) = begun(at(Reached::CopyWhole)).await;
    let disk = std::fs::File::options().write(true).open(&k.disk).unwrap();
    disk.set_len(8 << 20).unwrap();
    drop(disk);
    let copies = copied_asleep(&r).await;
    let mut steps = r.keeper.round(true).await;
    fake.is_there.notified().await;
    copy_is_over(&r, &copies).await;
    steps.shutdown().await;
}

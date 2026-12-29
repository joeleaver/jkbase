//! Devices for the tests of disk copies: a disk is a file, its frozen view a copy of that file. What
//! they are asked for is noted in order, with how many data files the provider held then. They panic
//! at two snapshots at once, and at a device still open where it must be closed.

use super::config::Setup;
use super::disk_copy::{Devices, Disk, Frozen, Hold, NotFrozen, Stamp, Whose};
use super::disk_limits::{DiskLimits, FsRoom};
use super::keys::BackupKeys;
use super::worker::Worker;
use crate::disk_health::moved::NoAnswer;
use crate::mail_vm::restore_mark;
use crate::slow_remote::tests::fake_s3::{FakeS3, FakeState};
use anyhow::{Result, anyhow};
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use jkbase_backup::record::open_record;
use jkbase_backup::{CopyRecord, ItemId, Sender, fetch_file};
use jkbase_common::disk_backup::PRICING;
use jkbase_control::store::{BackupCopy, MailboxPlane, Project, ProjectState, Store};
use jkbase_pace::ReadLimit;
use jkbase_s3::StorageClass;
use jkbase_seal::{HostKey, Identity};
use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Notify;

type Hook = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
pub(super) struct Said {
    /// `<what> <project> <data files at the provider>`.
    pub(super) log: Vec<String>,
    /// Snapshots in place: never more than one.
    pub(super) in_place: usize,
    /// One that isn't ours is in the way.
    pub(super) occupied: bool,
    /// Projects whose app sleeps.
    pub(super) asleep: HashSet<String>,
    /// What the next freezes answer instead of freezing.
    pub(super) refuse: VecDeque<NotFrozen>,
    /// Projects whose freeze always fails.
    pub(super) broken: HashSet<String>,
    pub(super) not_exact: bool,
    /// The guest, after its move.
    pub(super) hangs: bool,
    pub(super) end_fails: bool,
    pub(super) memory: Option<Whose>,
    /// A read may still be under way when a snapshot is ended.
    pub(super) may_hang: bool,
    /// The frozen device is this many bytes short.
    pub(super) short_by: u64,
}

pub(super) struct StandIn {
    pub(super) dir: PathBuf,
    said: Arc<Mutex<Said>>,
    s3: Arc<Mutex<FakeState>>,
    /// Called with the project once frozen, and before each chunk is read.
    pub(super) on_freeze: Mutex<Option<Hook>>,
    pub(super) on_chunk: Mutex<Option<Hook>>,
    /// The next look at a disk tells the first, and answers what it saw once the second is told.
    pub(super) hold_look: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    /// The same for the next look for other snapshots, which answers what is so by then.
    pub(super) hold_occupied: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
}

fn data_files(s3: &Mutex<FakeState>) -> usize {
    let s3 = s3.lock().unwrap();
    s3.objects.keys().filter(|k| k.starts_with("o/")).count()
}

fn is_open(path: &Path) -> bool {
    let fds = std::fs::read_dir("/proc/self/fd").unwrap().flatten();
    fds.filter_map(|fd| std::fs::read_link(fd.path()).ok())
        .any(|p| p == path)
}

impl StandIn {
    pub(super) fn said(&self) -> MutexGuard<'_, Said> {
        self.said.lock().unwrap()
    }

    fn note(&self, what: &str, pid: &str) {
        let files = data_files(&self.s3);
        self.said().log.push(format!("{what} {pid} {files}"));
    }

    pub(super) fn image(&self, pid: &str) -> PathBuf {
        self.dir.join(format!("{pid}.img"))
    }

    fn freeze_now(&self, pid: &str) -> Result<Frozen, NotFrozen> {
        self.note("freeze", pid);
        let mut said = self.said();
        if let Some(why) = said.refuse.pop_front() {
            return Err(why);
        }
        if said.broken.contains(pid) {
            return Err(NotFrozen::Failed(anyhow!("a broken disk")));
        }
        assert_eq!(said.in_place, 0, "a second snapshot at once");
        said.in_place += 1;
        let image = File::open(self.image(pid)).unwrap();
        let view = self.dir.join(format!("{pid}.view"));
        std::fs::copy(self.image(pid), &view).unwrap();
        let writer = File::options().write(true).open(&view).unwrap();
        let len = writer.metadata().unwrap().len();
        writer.set_len(len - said.short_by).unwrap();
        let md = image.metadata().unwrap();
        let direct = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(&view);
        Ok(Frozen {
            image,
            view: direct.or_else(|_| File::open(&view)).unwrap(),
            asleep: said.asleep.contains(pid).then(|| Stamp::of(&md)),
            hold: Box::new(StandInHold {
                pid: pid.to_string(),
                view,
                image: self.image(pid),
                said: self.said.clone(),
                s3: self.s3.clone(),
                ended: false,
            }),
        })
    }
}

impl Devices for StandIn {
    fn disk<'a>(&'a self, pid: &'a str) -> BoxFuture<'a, Result<Option<Disk>>> {
        let md = std::fs::metadata(self.image(pid)).ok();
        let disk = md.map(|md| Disk {
            allocated: md.blocks() * 512,
            area_bytes: md.len(),
            areas: self.dir.clone(),
        });
        let held = self.hold_look.lock().unwrap().take();
        async {
            if let Some((looked, go_on)) = held {
                looked.notify_one();
                go_on.notified().await;
            }
            Ok(disk)
        }
        .boxed()
    }

    /// As the real ones: by the files beside the disk, here under [`Self::dir`].
    fn being_restored<'a>(&'a self, plane: &'a MailboxPlane) -> BoxFuture<'a, Result<bool>> {
        let said = restore_mark::in_between(&self.dir, plane);
        async { said }.boxed()
    }

    fn unchanged<'a>(&'a self, pid: &'a str, stamp: Stamp) -> BoxFuture<'a, Result<bool>> {
        self.note("unchanged?", pid);
        let md = std::fs::metadata(self.image(pid)).unwrap();
        let same = self.said().asleep.contains(pid) && Stamp::of(&md) == stamp;
        async move { Ok(same) }.boxed()
    }

    fn occupied(&self) -> BoxFuture<'_, Result<Option<String>>> {
        let held = self.hold_occupied.lock().unwrap().take();
        async move {
            if let Some((looked, go_on)) = held {
                looked.notify_one();
                go_on.notified().await;
            }
            let said = self.said();
            let occupied = said.occupied || said.in_place > 0;
            Ok(occupied.then(|| "another".to_string()))
        }
        .boxed()
    }

    fn freeze<'a>(&'a self, pid: &'a str) -> BoxFuture<'a, Result<Frozen, NotFrozen>> {
        let frozen = self.freeze_now(pid);
        let hook = self.on_freeze.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(pid);
        }
        async { frozen }.boxed()
    }

    fn memory_snapshot(&self, pid: &str) -> Option<Whose> {
        let hook = self.on_chunk.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(pid);
        }
        self.said().memory
    }
}

/// For who only hands them over.
pub(super) struct NoDevices;

impl Devices for NoDevices {
    fn disk<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Option<Disk>>> {
        async { Ok(None) }.boxed()
    }

    fn being_restored<'a>(&'a self, _: &'a MailboxPlane) -> BoxFuture<'a, Result<bool>> {
        async { Ok(false) }.boxed()
    }

    fn unchanged<'a>(&'a self, _: &'a str, _: Stamp) -> BoxFuture<'a, Result<bool>> {
        async { Ok(false) }.boxed()
    }

    fn occupied(&self) -> BoxFuture<'_, Result<Option<String>>> {
        async { Ok(None) }.boxed()
    }

    fn freeze<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Frozen, NotFrozen>> {
        async { Err(NotFrozen::NoDisk) }.boxed()
    }

    fn memory_snapshot(&self, _: &str) -> Option<Whose> {
        None
    }
}

struct StandInHold {
    pid: String,
    view: PathBuf,
    image: PathBuf,
    said: Arc<Mutex<Said>>,
    s3: Arc<Mutex<FakeState>>,
    ended: bool,
}

impl StandInHold {
    fn note(&self, what: &str) {
        let line = format!("{what} {} {}", self.pid, data_files(&self.s3));
        self.said.lock().unwrap().log.push(line);
    }
}

impl Hold for StandInHold {
    fn still_exact(&self) -> BoxFuture<'_, Result<()>> {
        self.note("exact?");
        assert!(!is_open(&self.view), "the device is still being read");
        let not = self.said.lock().unwrap().not_exact;
        async move { if not { Err(anyhow!("torn")) } else { Ok(()) } }.boxed()
    }

    fn guest_was_well(&self) -> BoxFuture<'_, Result<()>> {
        self.note("well?");
        let not = self.said.lock().unwrap().hangs;
        async move { if not { Err(NoAnswer.into()) } else { Ok(()) } }.boxed()
    }

    fn end(mut self: Box<Self>) -> BoxFuture<'static, Result<()>> {
        self.note("end");
        self.ended = true;
        let mut said = self.said.lock().unwrap();
        if !said.may_hang {
            assert!(!is_open(&self.view), "the device is still open");
            assert!(!is_open(&self.image), "the image is still open");
        }
        let fails = said.end_fails;
        said.occupied |= fails;
        said.in_place -= 1;
        async move { if fails { Err(anyhow!("held")) } else { Ok(()) } }.boxed()
    }
}

impl Drop for StandInHold {
    fn drop(&mut self) {
        if !self.ended {
            self.note("dropped");
            self.said.lock().unwrap().in_place -= 1;
        }
    }
}

/// A worker that offers disk backups, its provider, and disks to copy.
pub(super) struct Rig {
    pub(super) dir: tempfile::TempDir,
    pub(super) store: Store,
    pub(super) s3: FakeS3,
    pub(super) keeper: Identity,
    pub(super) recovery: Identity,
    pub(super) worker: Worker,
    pub(super) devices: Arc<StandIn>,
}

/// A megabyte of `n`s, which is no hole.
pub(super) const MB: usize = 1 << 20;

pub(super) async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("ctl.redb")).unwrap();
    let s3 = FakeS3::start("nightly").await;
    s3.state().lock_days = 30;
    let (keeper, recovery) = (Identity::generate(), Identity::generate());
    let [work_dir, disks] = ["work", "disks"].map(|d| dir.path().join(d));
    std::fs::create_dir(&work_dir).unwrap();
    std::fs::create_dir(&disks).unwrap();
    let to = vec![keeper.to_public(), recovery.to_public()];
    let setup = Setup {
        sender: Sender::new(s3.client(), to, StorageClass::Standard, work_dir.clone()).unwrap(),
        file_charge: 0,
        offer_disk_backups: true,
        hourly: None,
        keys: Arc::new(BackupKeys {
            host_key: HostKey::create_file(&dir.path().join("host.key")).unwrap(),
            recovery: recovery.to_public(),
        }),
        work_dir,
        reports: Default::default(),
    };
    let devices = Arc::new(StandIn {
        dir: disks,
        said: Arc::default(),
        s3: s3.state.clone(),
        on_freeze: Mutex::default(),
        on_chunk: Mutex::default(),
        hold_look: Mutex::default(),
        hold_occupied: Mutex::default(),
    });
    Rig {
        worker: Worker::new(setup, store.clone(), Default::default()),
        dir,
        store,
        s3,
        keeper,
        recovery,
        devices,
    }
}

/// [`DiskLimits`] that no test waits for, with all the room there is.
pub(super) fn limits() -> DiskLimits {
    DiskLimits {
        pace: ReadLimit::none(),
        freeze_again: Duration::ZERO,
        send_again: Duration::ZERO,
        ask_every: Duration::from_millis(20),
        room: Arc::new(|_| {
            Ok(FsRoom {
                dev: 1,
                total: 100 << 30,
                free: 90 << 30,
            })
        }),
        ..DiskLimits::default()
    }
}

impl Rig {
    /// `tenant`'s project `id`, its backups on, with a disk of 3 MB: data, a hole, and data.
    pub(super) fn project(&self, id: &str, tenant: &str) -> (Project, ItemId) {
        let mut p = Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some(tenant.into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
        };
        self.store.create_project(&p).unwrap();
        p = self.store.get_project(id).unwrap().unwrap();
        let image = File::create(self.devices.image(id)).unwrap();
        image.set_len(3 * MB as u64).unwrap();
        image.write_all_at(&vec![1; MB], 0).unwrap();
        image.write_all_at(&vec![3; MB], 2 * MB as u64).unwrap();
        image.sync_all().unwrap();
        let item = self.turn_on(&p);
        (p, item)
    }

    pub(super) fn turn_on(&self, p: &Project) -> ItemId {
        let price = Some(PRICING.micro_usd_per_gb_month);
        let generation = p.generation.as_deref().unwrap();
        self.store
            .set_disk_backup(&p.id, generation, price)
            .unwrap();
        self.store.live_backup_items(p).unwrap().read[0].0
    }

    pub(super) fn turn_off(store: &Store, p: &Project) {
        let generation = p.generation.as_deref().unwrap();
        store.set_disk_backup(&p.id, generation, None).unwrap();
    }

    pub(super) fn devices(&self) -> Arc<dyn Devices> {
        self.devices.clone()
    }

    pub(super) fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.devices.said().log)
    }

    /// How many objects the provider holds under `prefix`.
    pub(super) fn held(&self, prefix: &str) -> usize {
        let s3 = self.s3.state();
        s3.objects.keys().filter(|k| k.starts_with(prefix)).count()
    }

    /// The records at the provider, as the keeper opens them, oldest first.
    pub(super) fn records(&self) -> Vec<CopyRecord> {
        let s3 = self.s3.state();
        let records = s3.objects.iter().filter(|(k, _)| k.starts_with("r/"));
        let mut out: Vec<(u64, CopyRecord)> = records
            .map(|(_, v)| {
                let sealed = v[0].data.as_ref().unwrap();
                let id = v[0].id.parse().unwrap();
                (id, open_record(&self.keeper, sealed).unwrap())
            })
            .collect();
        out.sort_by_key(|(id, _)| *id);
        out.into_iter().map(|(_, r)| r).collect()
    }

    /// The disk that `record` names, fetched and opened.
    pub(super) async fn restored(&self, record: &CopyRecord) -> Vec<u8> {
        let back = tempfile::tempdir_in(self.dir.path()).unwrap();
        let dst = back.path().join("img");
        fetch_file(&self.s3.client(), &record.files[0], back.path(), &dst)
            .await
            .unwrap();
        std::fs::read(dst).unwrap()
    }

    pub(super) fn copies(&self, item: &ItemId) -> Vec<BackupCopy> {
        self.store.list_backup_copies(item).unwrap()
    }

    /// No snapshot, nothing in the work dir, nobody's retire note held back.
    pub(super) fn assert_nothing_left(&self) {
        assert_eq!(self.devices.said().in_place, 0, "a snapshot is left");
        let work = std::fs::read_dir(&self.worker.setup.work_dir).unwrap();
        let left: Vec<_> = work.map(|f| f.unwrap().file_name()).collect();
        assert!(left.is_empty(), "the work dir isn't empty: {left:?}");
        assert!(self.worker.nothing_in_flight());
    }

    /// Neither a record nor its row.
    pub(super) fn assert_no_copy(&self, item: &ItemId) {
        assert_eq!(self.held("r/"), 0);
        assert!(self.copies(item).is_empty());
        self.assert_nothing_left();
    }
}

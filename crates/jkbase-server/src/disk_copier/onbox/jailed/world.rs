//! A jailed VM at work on a 256 MiB disk, and the server that runs it.

use super::*;
use crate::data_disk::DisksByRole;
use crate::disk_moves::onbox::real_vm::{look, make, silence::jailed_firecracker_in};
use crate::disk_recovery::loop_of;
use crate::tap::slot_identity;
use crate::vm_launch::{Kind, Launcher, jail_uid};
use jkbase_control::store::Store;
use jkbase_orch::vm::{VmConfig, VmInstance, snapshot::files_in};
use std::cell::Cell;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

pub(super) const LEN: usize = 256 * MB;
const OCTET: u8 = 9;
const PARENT: &str = "/sys/fs/cgroup/jkbase-mail";

pub(super) type Platform = Arc<Mutex<PlatformState>>;

/// A whole disk, with holes for its zeros. Not by `cp`: not every one reads a device to its end.
fn copy_disk(from: &Path, to: &Path) {
    let (mut from, to) = (File::open(from).unwrap(), File::create(to).unwrap());
    let (mut buf, zeros) = (vec![0; MB], vec![0; MB]);
    let mut at = 0;
    while let n @ 1.. = from.read(&mut buf).unwrap() {
        if buf[..n] != zeros[..n] {
            to.write_all_at(&buf[..n], at as u64).unwrap();
        }
        at += n;
    }
    assert_eq!(at, LEN, "not a whole disk");
    to.set_len(LEN as u64).unwrap();
}

/// A server over `dir`, whose mail disks are under `mail/`, that has settled what is there.
pub(super) async fn server(dir: &Path) -> Platform {
    let store = Store::open(&dir.join("control.redb")).unwrap();
    let mut plat = PlatformState::for_test(dir, store);
    plat.data_disk = Arc::new(DisksByRole::named(dir, prefix()).unwrap());
    plat.firecracker_bin = jailed_firecracker_in(dir);
    let platform = Arc::new(Mutex::new(plat));
    settle(&platform).await;
    platform
}

/// As adoption takes a survivor over, but for its agent, routes and project.
pub(super) async fn adopt(platform: &Platform, id: &str) {
    let mut plat = platform.lock().await;
    let run = vm_paths::run(&plat.data_dir, id);
    let mut rec = handoff::read_strict(&run, id).unwrap();
    let vm = Launcher::of(&plat).adopt(id, &rec.tap, rec.fc_pid, rec.fc_starttime);
    let recorded = rec.loop_dev.clone().unwrap();
    let on = loop_of(plat.data_disk.as_ref(), id, rec.fc_pid, &recorded);
    let host = plat.host_id.clone();
    let token = plat.lease.acquire(id, &host, DISK_LEASE_TTL).await.unwrap();
    let disks = plat.data_disk.clone();
    let adopted = disks.adopt_writer(id, &token, &on, rec.fc_pid, rec.fc_starttime);
    adopted.await.unwrap();
    rec.loop_dev = Some(on);
    handoff::write(&run, id, &rec).unwrap();
    runs(&mut plat, id, vm.unwrap(), token);
}

fn runs(plat: &mut PlatformState, id: &str, vm: VmInstance, token: FenceToken) {
    plat.vms.insert(id.into(), vm);
    plat.disk_tokens.insert(id.into(), token);
    plat.vm_states.insert(id.into(), VmLifecycle::Running);
    plat.vm_incarnations.commit(id);
}

/// A copy as [`DiskCopier`] makes one, step by step.
pub(super) struct Trip<'a> {
    rt: &'a tokio::runtime::Runtime,
    platform: Platform,
    pub copies: Copies,
    id: String,
    at_work: Cell<Option<AtWork>>,
}

impl<'a> Trip<'a> {
    pub fn prepare(rt: &'a tokio::runtime::Runtime, platform: &Platform, id: &str) -> Self {
        let trip = Self::of(rt, platform, id);
        trip.at_work.set(Some(trip.copies.prepare(id).unwrap()));
        trip
    }

    fn of(rt: &'a tokio::runtime::Runtime, platform: &Platform, id: &str) -> Self {
        let disks = platform.blocking_lock().data_disk.clone();
        Self {
            rt,
            platform: platform.clone(),
            copies: disks.copies_of(id).unwrap().clone(),
            id: id.into(),
            at_work: Cell::new(None),
        }
    }

    pub fn build(&self) -> Arc<CopyDevices> {
        self.copies.build(&self.id).unwrap().upgrade().unwrap()
    }

    pub fn devices(&self) -> Arc<CopyDevices> {
        self.copies.devices(&self.id).unwrap()
    }

    pub fn lock(&self) -> VmGuard {
        let locks = self.platform.blocking_lock().vm_locks.clone();
        locks.try_lock(&self.id).unwrap()
    }

    pub fn running(&self) -> Running {
        let plat = self.platform.blocking_lock();
        let run = vm_paths::run(&plat.data_dir, &self.id);
        Running::of(&plat, &self.id, run, self.rt.handle().clone()).unwrap()
    }

    /// The move there, or back, over `api` if that isn't the VM's own.
    pub fn go(
        &self,
        d: &CopyDevices,
        api: Option<&pause::Api>,
        at: &dyn Fn(Step),
        is_back: bool,
    ) -> Moved {
        let (lock, r) = (self.lock(), self.running());
        assert!(r.drive.is_jailed());
        let vm = Vm {
            api: api.unwrap_or(&r.api),
            drive_id: "data",
            drive: &r.drive,
            records: &r.records,
            held: &r.held,
            doubt: doubt(r.fc.pid, r.fc.starttime).until(Instant::now() + PUSH_WAIT),
            budget: pause::BUDGET,
            is_jailed: r.drive.is_jailed(),
            at,
        };
        if is_back {
            return back(&lock, d, &vm);
        }
        let from = loop_open_by(r.fc.pid, &self.copies.img(&self.id));
        there(&lock, d, &from.unwrap().unwrap(), &vm)
    }

    pub fn there(&self, d: &CopyDevices, at: &dyn Fn(Step)) -> Moved {
        self.go(d, None, at, false)
    }

    pub fn back(&self, d: &CopyDevices, at: &dyn Fn(Step)) -> Moved {
        self.go(d, None, at, true)
    }

    /// The copy is over: from here on only the sweeper ends what is left of it.
    pub fn sweep_clear(&self) {
        if let Some(at_work) = self.at_work.take() {
            self.copies.done(&self.id, at_work);
        }
        let until = Instant::now() + SOON;
        let mut last = None;
        while !self.copies.is_clear(&self.id).unwrap() {
            assert!(Instant::now() < until, "not swept: {last:?}");
            last = Some(self.rt.block_on(async {
                let site = Site::of(&self.platform, &self.id).await.unwrap();
                sweep_disk(&self.platform, &site, &self.id).await
            }));
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

pub(crate) struct Jailed {
    pub rt: tokio::runtime::Runtime,
    /// `None` between two servers.
    platform: Option<Platform>,
    pub dir: PathBuf,
    pub id: String,
    pub img: PathBuf,
    pub log: PathBuf,
    pub launcher: Launcher,
    pub pid: u32,
    parent_is_ours: bool,
}

impl Jailed {
    /// A guest at work. `None` where the variables aren't set.
    pub fn boot(tag: &str) -> Option<Self> {
        let mut j = Self::asleep(tag)?;
        j.start(None);
        wait_for(&j.log, 45);
        j.assert_right("booted");
        Some(j)
    }

    /// The same, never without requests waiting for its disk: eight writers, a syncing one, and one that
    /// reads past the cache on each drive.
    pub fn boot_hard(tag: &str) -> Option<Self> {
        let mut j = Self::asleep(tag)?;
        j.make_hard();
        j.start(None);
        wait_for(&j.log, 45);
        j.assert_right("booted");
        Some(j)
    }

    /// Before its first boot.
    pub fn make_hard(&self) {
        let hard = format!(
            "debugfs -w -R 'write /dev/null hard' {}",
            self.img.display()
        );
        eprint!("{}", sh(&hard));
    }

    /// Its disk, and no VM yet. `tag` is short: a socket's path has 108 bytes at most.
    pub fn asleep(tag: &str) -> Option<Self> {
        Self::asleep_on(tag, |_| {})
    }

    /// The same, after `mount` had its new directory.
    pub fn asleep_on(tag: &str, mount: impl FnOnce(&Path)) -> Option<Self> {
        // The parts of each pause.
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .try_init();
        let is_set = |k| std::env::var_os(k).is_some();
        if !is_set("JKB_DATA") || !is_set("JKB_FC_RELEASE") {
            eprintln!("skip: set JKB_DATA, JKB_FC_RELEASE");
            return None;
        }
        let net = |pid| std::fs::read_link(format!("/proc/{pid}/ns/net")).unwrap();
        assert_ne!(net("self"), net("1"), "run it under tools/onbox-ns.sh");
        let project = format!("{tag}{}", std::process::id());
        let id = format!("{project}.mail");
        let dir = PathBuf::from(format!("/var/tmp/{}{project}", prefix()));
        std::fs::create_dir(&dir).unwrap();
        mount(&dir);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let platform = rt.block_on(server(&dir));
        let plat = platform.blocking_lock();
        let img = plat.data_disk.copies_of(&id).unwrap().img(&id);
        let launcher = Launcher::of(&plat);
        drop(plat);
        let j = Self {
            rt,
            platform: Some(platform),
            log: vm_paths::run(&dir, &id).join(&id).join("console.log"),
            launcher,
            pid: 0,
            parent_is_ours: !Path::new(PARENT).exists(),
            dir,
            id,
            img,
        };
        let kernel = PathBuf::from(std::env::var("JKB_DATA").unwrap()).join("vmlinux.bin");
        std::fs::copy(kernel, j.dir.join("vmlinux")).unwrap();
        make(&j.dir, &j.img);
        for f in ["vmlinux", "rootfs.ext4"] {
            // The jail links them: root's, and nobody's to write.
            let ro = std::fs::Permissions::from_mode(0o444);
            std::fs::set_permissions(j.dir.join(f), ro).unwrap();
        }
        let (tap, uid) = (slot_identity(OCTET).0, j.uid());
        let made = sh(&format!(
            "ip tuntap add dev {tap} mode tap user {uid} && ip link set {tap} up && echo made"
        ));
        assert!(made.contains("made"), "{made}");
        Some(j)
    }

    pub fn uid(&self) -> u32 {
        jail_uid(VmRole::Mail, &slot_identity(OCTET).0).unwrap()
    }

    pub fn platform(&self) -> &Platform {
        self.platform.as_ref().unwrap()
    }

    pub fn copies(&self) -> Copies {
        Trip::of(&self.rt, self.platform(), &self.id).copies
    }

    /// Boot it, or wake it from the snapshot in `from`, on what an attach gives it.
    pub fn start(&mut self, from: Option<&Path>) {
        let (tap, ip, mac) = slot_identity(OCTET);
        let (platform, id) = (self.platform().clone(), self.id.clone());
        let started = self.rt.block_on(async {
            let plat = platform.lock().await;
            let (disks, lease) = (plat.data_disk.clone(), plat.lease.clone());
            let (host, locks) = (plat.host_id.clone(), plat.vm_locks.clone());
            drop(plat);
            let _lock = locks.lock(&id, SOON).await.unwrap();
            let mib = (LEN / MB) as u64;
            let guard = fence_data_disk(&disks, &lease, &host, &id, mib, &self.launcher);
            let guard = guard.await.unwrap();
            let config = VmConfig {
                firecracker_bin: jailed_firecracker_in(&self.dir),
                kernel_path: self.dir.join("vmlinux"),
                rootfs_path: self.dir.join("rootfs.ext4"),
                metadata_image_path: None,
                layer_paths: Vec::new(),
                data_disk_path: Some(guard.device()),
                vcpu_count: 1,
                mem_size_mib: 256,
                tap_device: Some(tap.clone()),
                guest_mac: Some(mac.clone()),
                guest_ip: None,
                gateway_ip: None,
                vsock_cid: None,
                runtime_cgroup_parent: None,
            };
            let vm = match from {
                None => self.launcher.start(&id, &config).await,
                Some(dir) => {
                    let (snap, mem) = files_in(dir);
                    self.launcher
                        .restore(&id, &config, Kind::Current, &snap, &mem)
                        .await
                }
            };
            let vm = vm.unwrap();
            let fc = vm.process().unwrap();
            let mut rec = record(&id, fc.pid, fc.starttime, &guard.loop_dev());
            (rec.tap, rec.ip, rec.mac) = (tap, ip, mac);
            handoff::write(&vm_paths::run(&self.dir, &id), &id, &rec).unwrap();
            runs(&mut *platform.lock().await, &id, vm, guard.disarm());
            fc.pid
        });
        self.pid = started;
    }

    /// The server ends and its VM runs on. Its handle, which would kill it, is given back.
    pub fn server_goes(&mut self) -> Option<VmInstance> {
        let platform = self.platform.take().unwrap();
        let vm = platform.blocking_lock().vms.remove(&self.id);
        let until = Instant::now() + SOON;
        while Arc::strong_count(&platform) > 1 {
            assert!(Instant::now() < until, "somebody still has the server");
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(platform);
        vm
    }

    /// The next one, which has settled and adopted the VM.
    pub fn next_server(&mut self) {
        let platform = self.rt.block_on(server(&self.dir));
        self.rt.block_on(adopt(&platform, &self.id));
        self.platform = Some(platform);
    }

    /// A copy, with the VM on the live device. A busy host may cut a pause off, which is no copy.
    pub(super) fn copied(&self) -> (Trip<'_>, Arc<CopyDevices>, Moved) {
        for _ in 0..10 {
            let trip = Trip::prepare(&self.rt, self.platform(), &self.id);
            let d = trip.build();
            let m = trip.there(&d, &|_| {});
            assert_ne!(m.on, On::Lost, "{m:?}");
            if m.error.is_none() {
                return (trip, d, m);
            }
            eprintln!("[jailed] no copy: {:#}", m.error.unwrap());
            drop(d);
            trip.sweep_clear();
        }
        panic!("never copied");
    }

    pub fn sweep_clear(&self) {
        Trip::of(&self.rt, self.platform(), &self.id).sweep_clear();
    }

    /// Let the data drive do one request and no more, by a rate limiter, until writes wait in its queue.
    /// For a guest that is [hard](Self::boot_hard).
    pub fn hold_writes(&self, api: &pause::Api) {
        // One request in an hour.
        Self::limit(api, 1, 3_600_000);
        // What the guest said last of its reads and writes that wait, and that all of it is said.
        let waits = || {
            let log = std::fs::read(&self.log).unwrap();
            let log = String::from_utf8_lossy(&log).into_owned();
            let said = log.lines().rev().find_map(|l| {
                let (r, w) = l.trim().strip_prefix("GUEST waits ")?.split_once(' ')?;
                Some((r.parse::<u32>().ok()?, w.parse::<u32>().ok()?))
            });
            (said.unwrap_or((0, 0)), confirmed(&self.log))
        };
        let until = Instant::now() + SOON;
        loop {
            let before = waits();
            // It says so twice a second.
            std::thread::sleep(Duration::from_secs(2));
            let now = waits();
            if now == before && now.0.1 > 0 {
                eprintln!(
                    "[jailed] held: {} reads and {} writes wait",
                    now.0.0, now.0.1
                );
                return;
            }
            assert!(Instant::now() < until, "no write waits: {now:?}");
        }
    }

    /// End that, also while the VM is paused.
    pub fn hold_no_more(api: &pause::Api) {
        // A size of 0 is no limiter.
        Self::limit(api, 0, 0);
    }

    fn limit(api: &pause::Api, size: u64, refill_ms: u64) {
        let said = sh(&format!(
            r#"curl -sS -o /dev/null -w '%{{http_code}}' --unix-socket {} -X PATCH http://localhost/drives/data \
               -d '{{"drive_id":"data","rate_limiter":{{"ops":{{"size":{size},"refill_time":{refill_ms}}}}}}}'"#,
            api.socket.display()
        ));
        assert_eq!(said, "204");
    }

    pub fn on_loop(&self) -> Option<PathBuf> {
        loop_open_by(self.pid, &self.img).unwrap()
    }

    pub fn root(&self) -> PathBuf {
        let mut roots = self.launcher.chroot_roots(&self.id).unwrap();
        assert_eq!(roots.len(), 1);
        roots.remove(0)
    }

    /// The node in the jail leads to `dev`, for the VMM alone, and this server holds that.
    pub fn assert_named(&self, dev: &Path, when: &str) {
        let node = std::fs::symlink_metadata(self.root().join("drives/data")).unwrap();
        let rdev = std::fs::metadata(dev).unwrap().rdev();
        assert_eq!(node.rdev(), rdev, "{when}: the node leads elsewhere");
        let theirs = (node.uid(), node.mode() & 0o777);
        assert_eq!(theirs, (self.uid(), 0o600), "{when}");
        assert!(has_open(std::process::id(), dev).unwrap(), "{when}: unheld");
    }

    /// The VM is on one plain loop, which outlasts its users, and its record, its node and this server's
    /// hold are of that one and no other is there.
    pub fn assert_right(&self, when: &str) {
        let on = self.on_loop().expect("on a loop");
        let list = format!("losetup -n -O NAME -j {}", self.img.display());
        let until = Instant::now() + Duration::from_secs(10);
        while sh(&list).trim() != on.to_str().unwrap() {
            assert!(Instant::now() < until, "{when}: {on:?}, but {}", sh(&list));
            std::thread::sleep(Duration::from_millis(5));
        }
        self.assert_named(&on, when);
        let rec = handoff::read_strict(&vm_paths::run(&self.dir, &self.id), &self.id).unwrap();
        assert_eq!(rec.loop_dev.as_deref(), on.to_str(), "{when}");
        let name = on.file_name().unwrap().to_str().unwrap();
        let clears = std::fs::read_to_string(format!("/sys/block/{name}/loop/autoclear"));
        assert_eq!(clears.unwrap().trim(), "0", "{when}: it goes with its user");
        assert!(self.copies().is_clear(&self.id).unwrap(), "{when}");
    }

    /// Have Firecracker open its disk's path anew, as after a reboot: it is the same disk.
    pub fn reopen_in_the_jail(&self) {
        let sock = self.platform().blocking_lock().vms[&self.id]
            .socket_path()
            .to_path_buf();
        let before = self.on_loop();
        let said = sh(&format!(
            r#"curl -sS -o /dev/null -w '%{{http_code}}' --unix-socket {} -X PATCH http://localhost/drives/data \
               -d '{{"drive_id":"data","path_on_host":"drives/data"}}'"#,
            sock.display()
        ));
        assert_eq!(said, "204");
        assert_eq!(self.on_loop(), before);
        wait_for(&self.log, confirmed(&self.log) + 5);
        no_harm_done(&self.log);
    }

    /// End the VM as a crash does: all it confirmed is on its loop, and in its image once the loop's pages
    /// are written. This server holds the loop, so the VM's end writes none. What tells a lost write from one
    /// not yet written is kept in a directory of its own, which only a failure leaves.
    pub fn end_and_check(&self) {
        // A dead VM has none open.
        let on = self.on_loop().expect("on a loop");
        self.rt.block_on(self.launcher.reap(&self.id)).unwrap();
        let (heard, harm) = (confirmed(&self.log), harm(&self.log));
        let kept = PathBuf::from(format!("/var/tmp/{}end-{}", prefix(), self.id));
        std::fs::create_dir(&kept).unwrap();
        std::fs::copy(&self.log, kept.join("console")).unwrap();
        let pids = std::fs::read_dir("/proc").unwrap().flatten();
        let pids = pids.filter_map(|p| p.file_name().to_str()?.parse::<u32>().ok());
        let by: Vec<_> = pids
            .filter(|p| has_open(*p, &on).unwrap_or(false))
            .collect();
        let state = format!(
            "{heard} confirmed, the guest's errors: {harm:#?}\n{on:?} is open by {by:?}, this is {}\n{}",
            std::process::id(),
            sh("losetup -l; dmsetup table; dmsetup info")
        );
        std::fs::write(kept.join("state"), state).unwrap();

        copy_disk(&self.img, &kept.join("before"));
        // Through the page cache that Firecracker wrote into.
        copy_disk(&on, &kept.join("device"));
        // This loop alone: a `sync` waits for every disk of the machine.
        let written = File::open(&on).unwrap().sync_all();
        copy_disk(&self.img, &kept.join("after"));
        let [before, device, after] = ["before", "device", "after"].map(|name| {
            // A replay changes it.
            let replayed = kept.join("replayed");
            copy_disk(&kept.join(name), &replayed);
            let (said, wrong) = look(&replayed, heard);
            std::fs::remove_file(&replayed).unwrap();
            std::fs::write(kept.join(format!("{name}.said")), said).unwrap();
            eprintln!("[jailed] {name}: {} wrong {wrong:?}", wrong.len());
            wrong
        });
        let verdict = match (before.is_empty(), device.is_empty(), after.is_empty()) {
            (_, false, _) => "LOST: the loop itself lacks what was confirmed",
            (_, true, false) => {
                "LOST BETWEEN LOOP AND IMAGE: only the loop has all, also after its write-out"
            }
            (false, true, true) => {
                "NOTHING LOST, READ TOO EARLY: the image was wrong only before the write-out"
            }
            (true, true, true) => {
                "NOTHING LOST, NOTHING SHOWN: the image lacked nothing even before the write-out"
            }
        };
        eprintln!("[jailed] VERDICT, {heard} confirmed: {verdict}");
        let dir = kept.display();
        assert!(harm.is_empty(), "{harm:#?}, see {dir}");
        assert!(written.is_ok(), "{written:?}, see {dir}");
        assert!(after.is_empty(), "the image: {after:?}, see {dir}");
        assert!(device.is_empty(), "the loop: {device:?}, see {dir}");
        std::fs::remove_dir_all(&kept).unwrap();
        eprintln!("[jailed] the guest confirmed {heard} files, none lost or stale");
    }
}

impl Drop for Jailed {
    fn drop(&mut self) {
        if let Err(e) = self.rt.block_on(self.launcher.reap(&self.id)) {
            eprintln!("[jailed] {} stays: {e}", self.id);
        }
        self.platform = None;
        // By name, whatever became of the test, and again: the snapshot goes before what it is of.
        let (p, id, img) = (prefix(), &self.id, self.img.display());
        sh(&format!(
            "for i in 1 2 3; do for d in $(dmsetup ls | cut -f1 | grep '^{p}.*{id}'); do dmsetup remove --retry $d; done; done
             for l in $(losetup -n -O NAME -j {img}); do losetup -d $l; done
             ip link del {}",
            slot_identity(OCTET).0
        ));
        let _ = std::fs::remove_dir_all(&self.dir);
        if self.parent_is_ours {
            // Only if it is empty.
            let _ = std::fs::remove_dir(PARENT);
        }
    }
}

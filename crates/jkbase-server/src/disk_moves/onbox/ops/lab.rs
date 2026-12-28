//! A server's own state around one app VM whose guest writes and confirms all the time, and a small
//! driver that brings a copy of its disk to a phase and later ends it.

use super::super::real_vm::sh;
use super::super::*;
use crate::boot::Planes;
use crate::disk_moves::records::DiskRecords;
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_lock::VmGuard;
use crate::{handoff, rootfs_cas};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::Store;
use jkbase_substrate::disk_copy::{AtWork, Copies, has_open};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Weak};

/// The tag of a lab whose disk is on a small filesystem of its own, to be filled up.
pub(super) const LOST: &str = "lost";

/// Also what a deploy makes of a smaller one, which would end the copy.
const DISK_MB: usize = 1024;

/// Numbered files as `real_vm`'s guest writes them, but numbered on from what a boot finds, and told by
/// HTTP, as the server's operations ask an agent there.
const INIT: &str = r#"#!/bin/busybox sh
B=/bin/busybox
$B mount -t devtmpfs dev /dev; $B mount -t proc proc /proc; $B mount -t tmpfs tmp /www
$B mkdir /www/_jkbase; echo ok > /www/_jkbase/health; echo ok > /www/_jkbase/sync; : > /www/bad
D=$($B awk '$4 ~ /^vd/ {d=$4} END {print d}' /proc/partitions)
$B mount -t ext4 /dev/$D /data || echo mount >> /www/bad
n=0
for f in /data/f*; do
  [ "$($B stat -c %s $f 2>/dev/null)" = 262144 ] || continue
  x=$($B uniq $f | $B tr '\n' ' '); x=${x% }
  [ ${#x} = 7 ] && x=$((1$x - 10000000)) && [ $x -gt $n ] && n=$x
done
echo $n > /www/found; $B cat /proc/sys/kernel/random/uuid > /www/boot; echo $n > /www/n
$B nc -ll -p 80 -e /bin/answer &
(while :; do $B dd if=/dev/urandom of=/data/noise bs=64k count=160 2>/dev/null; done) &
while :; do
  n=$((n+1))
  $B yes $($B printf %07d $n) | $B head -c 262144 | $B dd of=/data/f$((n % 40)) bs=64k iflag=fullblock conv=fsync 2>/dev/null &&
    echo $n > /www/n.new && $B mv /www/n.new /www/n || echo "write $n" >> /www/bad
  if [ $n -gt 40 ]; then
    o=$((n - 20)); echo 3 > /proc/sys/vm/drop_caches
    [ "$($B uniq /data/f$((o % 40)))" = $($B printf %07d $o) ] || echo "stale $o" >> /www/bad
  fi
done
"#;

/// Its web server: busybox's own refuses the whole address in the request line, which the server sends.
const ANSWER: &str = r#"#!/bin/busybox sh
read -r how at rest; at=${at#http://}; at=/www/${at#*/}
while read -r head && [ ${#head} -gt 1 ]; do :; done
if [ -f $at ]; then s="200 OK"; else s="404 Not Found"; at=/dev/null; fi
/bin/busybox printf 'HTTP/1.1 %s\r\nConnection: close\r\n\r\n' "$s"; /bin/busybox cat $at
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    None,
    Prepared,
    Built,
    Moved,
    Dropped,
    /// On its way back when the operation comes, which queues for the VM's lock.
    Returning,
}

pub(super) const PHASES: [Phase; 6] = [
    Phase::None,
    Phase::Prepared,
    Phase::Built,
    Phase::Moved,
    Phase::Dropped,
    Phase::Returning,
];

/// A copy at its phase.
pub(super) struct Copy {
    /// While the driver has this, the copy isn't the sweep's.
    _at_work: Option<AtWork>,
    pub d: Option<Weak<CopyDevices>>,
    /// Confirmed before the view was frozen.
    heard: Option<usize>,
}

pub(super) struct Lab {
    pub planes: Planes,
    pub rt: tokio::runtime::Runtime,
    pub id: String,
    pub dir: PathBuf,
    pub place: Place,
    pub most: Arc<AtomicUsize>,
    /// Told each step of a move.
    pub at: fn(Step),
    ended: Arc<AtomicBool>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.ended.store(true, SeqCst);
        kill_vms(&self.dir);
        let _ = self.copies().end(&self.id);
        clean(&self.dir, &self.id);
    }
}

fn kill_vms(dir: &Path) {
    for (pid, _) in rootfs_cas::list_runtime_firecrackers(&dir.join("run")) {
        // SAFETY: no pointers; it is ours, by its socket's path.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    std::thread::sleep(Duration::from_secs(1));
}

/// Remove all there is of a lab, whichever server made it.
pub(super) fn clean(dir: &Path, id: &str) {
    kill_vms(dir);
    let place = place(dir);
    for d in [place.frozen(id), place.live(id)] {
        sh(&format!("dmsetup remove --retry '{d}'"));
    }
    for l in loops(&img(dir, id)) {
        sh(&format!("losetup -d {l}"));
    }
    for d in ["data-disks", "snapshots"] {
        sh(&format!("umount {}/{d}", dir.display()));
    }
    // The parent too, or the next test finds no free machine. It stays while another VM is in it.
    for group in [&format!("jkbase-runtime/{id}"), "jkbase-runtime"] {
        let _ = std::fs::remove_dir(Path::new("/sys/fs/cgroup").join(group));
    }
    let _ = std::fs::remove_dir_all(dir);
}

pub(super) fn place(dir: &Path) -> Place {
    Place {
        prefix: prefix(),
        ..Place::new(dir.join("areas"))
    }
}

pub(super) fn img(dir: &Path, id: &str) -> PathBuf {
    dir.join("data-disks").join(format!("{id}.img"))
}

pub(super) fn loops(img: &Path) -> Vec<String> {
    let list = sh(&format!("losetup -n -O NAME -j {}", img.display()));
    list.split_whitespace().map(String::from).collect()
}

/// What the guest at `ip` answers.
pub(super) fn fetch(ip: &str, page: &str) -> Option<String> {
    let addr = format!("{ip}:80").parse().unwrap();
    let mut c = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(1)).ok()?;
    c.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(c, "GET /{page} HTTP/1.0\r\n\r\n").ok()?;
    let mut all = String::new();
    c.read_to_string(&mut all).ok()?;
    let (head, body) = all.split_once("\r\n\r\n")?;
    head.contains(" 200 ").then(|| body.trim().to_string())
}

/// The bridge, and a directory with a guest to boot. `None` where the variables aren't set. Must run in
/// a network namespace of its own.
pub(super) fn make(tag: &str) -> Option<(PathBuf, String)> {
    if ["JKB_DATA", "JKB_FC_RELEASE"]
        .map(std::env::var_os)
        .contains(&None)
    {
        eprintln!("skip: set JKB_DATA, JKB_FC_RELEASE");
        return None;
    }
    let links = sh("ip -o link show type bridge");
    assert!(links.trim().is_empty(), "not a netns of its own: {links}");
    let net = "ip link add jkbr0 type bridge && ip addr add 172.16.0.1/24 dev jkbr0 && ip link set jkbr0 up";
    assert_eq!(sh(net), "");

    let id = format!("{}{tag}-{}", prefix(), std::process::id());
    let dir = PathBuf::from("/var/tmp").join(&id);
    std::fs::create_dir(&dir).unwrap();
    let (root, hash) = (dir.join("guest"), "d".repeat(64));
    for d in ["bin", "sbin", "dev", "data", "proc", "www"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    if tag == LOST {
        let disks = dir.join("data-disks");
        std::fs::create_dir(&disks).unwrap();
        let tmpfs = "mount -t tmpfs -o size=1200M jkdm-tmpfs";
        assert_eq!(sh(&format!("{tmpfs} {}", disks.display())), "");
    }
    for d in ["base-rootfs", "run", "snapshots", "logs", "baselayers"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    // A sleep writes 3 GiB of memory, two while the last one is still mapped. On a busy disk that
    // passes the server's limit for it, copy or not.
    if std::env::var_os("JKDM_MEM_TMPFS").is_some() {
        let on = dir.join("snapshots");
        let tmpfs = "mount -t tmpfs -o size=7G jkdm-tmpfs";
        assert_eq!(sh(&format!("{tmpfs} {}", on.display())), "");
    }
    std::fs::copy("/usr/bin/busybox", root.join("bin/busybox")).unwrap();
    std::fs::write(root.join("sbin/init"), INIT).unwrap();
    std::fs::write(root.join("bin/answer"), ANSWER).unwrap();
    let rootfs = rootfs_cas::blob_path(&dir.join("base-rootfs"), &hash);
    let (r, to) = (root.display(), rootfs.display());
    let made = sh(&format!(
        "chmod 755 {r}/sbin/init {r}/bin/answer && mkfs.ext4 -q -d {r} {to} 32M && echo made"
    ));
    assert!(made.contains("made"), "{made}");
    Some((dir, id))
}

impl Lab {
    /// `None` as [`make`]. The project is up.
    pub fn new(tag: &str) -> Option<Lab> {
        let (dir, id) = make(tag)?;
        let lab = Lab::open(dir, id);
        // The most Firecrackers seen at once.
        let (run, most, ended) = (lab.dir.join("run"), lab.most.clone(), lab.ended.clone());
        std::thread::spawn(move || {
            while !ended.load(SeqCst) {
                most.fetch_max(rootfs_cas::list_runtime_firecrackers(&run).len(), SeqCst);
                std::thread::sleep(Duration::from_millis(3));
            }
        });
        lab.create();
        Some(lab)
    }

    /// A server's state over what [`make`] made. Nothing is adopted or booted.
    pub fn open(dir: PathBuf, id: String) -> Lab {
        let var = |k: &str| PathBuf::from(std::env::var_os(k).unwrap());
        let (fc_data, fc_release) = (var("JKB_DATA"), var("JKB_FC_RELEASE"));
        let _ = tracing_subscriber::fmt()
            .with_env_filter("warn,jkbase_server::disk_moves=info")
            .with_ansi(false)
            .try_init();
        let hash = "d".repeat(64);
        let rootfs = rootfs_cas::blob_path(&dir.join("base-rootfs"), &hash);
        let store = Store::open(&dir.join("db.redb")).unwrap();
        let mut plat = PlatformState::for_test(&dir, store);
        let place = place(&dir);
        let disks = jkbase_substrate::LocalLoop::open_with(dir.join("data-disks"), place.clone());
        plat.data_disk = Arc::new(disks.unwrap());
        plat.firecracker_bin = fc_release.join("firecracker-v1.15.1-x86_64");
        plat.kernel_path = fc_data.join("vmlinux.bin");
        plat.base_rootfs_path = rootfs;
        plat.base_rootfs_hash = hash;
        let logs = dir.join("logs");
        let planes = Planes {
            platform: Arc::new(tokio::sync::Mutex::new(plat)),
            routing: Default::default(),
            domains: Default::default(),
            shipper: LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json")),
        };
        Lab {
            planes,
            rt: tokio::runtime::Runtime::new().unwrap(),
            place,
            id,
            dir,
            most: Default::default(),
            at: |_| {},
            ended: Default::default(),
        }
    }

    /// The project with an empty disk, up and past its first files.
    pub fn create(&self) {
        let img = self.img();
        let made = sh(&format!(
            "truncate -s {DISK_MB}M {0} && mkfs.ext4 -q -F {0} && echo made",
            img.display()
        ));
        assert!(made.contains("made"), "{made}");
        std::fs::create_dir_all(self.dir.join("hosting").join(&self.id).join("live")).unwrap();
        let project = crate::vm_test_host::project(&self.id);
        self.plat(|p| p.store.create_project(&project).unwrap());
        self.deploy();
        self.wait_for(45);
    }

    pub fn deploy(&self) {
        let commit = jkbase_control::api::DeployCommit::unobserved();
        let done = crate::vm_ops::deploy(self.planes.clone(), self.id.clone(), commit);
        self.rt.block_on(done).unwrap();
    }

    pub fn plat<T>(&self, f: impl FnOnce(&mut PlatformState) -> T) -> T {
        self.rt
            .block_on(async { f(&mut *self.planes.platform.lock().await) })
    }

    pub fn lock(&self) -> VmGuard {
        let locks = self.plat(|p| p.vm_locks.clone());
        self.rt
            .block_on(locks.lock(&self.id, Duration::from_secs(20)))
            .expect("the VM's lock")
    }

    pub fn copies(&self) -> Copies {
        self.plat(|p| p.data_disk.copies_of("app").cloned().unwrap())
    }

    pub fn img(&self) -> PathBuf {
        img(&self.dir, &self.id)
    }

    pub fn loops(&self) -> Vec<String> {
        loops(&self.img())
    }

    pub fn state(&self) -> Option<VmLifecycle> {
        self.plat(|p| p.vm_states.get(&self.id).copied())
    }

    fn try_get(&self, page: &str) -> Option<String> {
        let vm = self.plat(|p| p.store.get_vm_allocation(&self.id)).ok()??;
        fetch(&vm.ip, page)
    }

    pub fn get(&self, page: &str) -> String {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(b) = self.try_get(page) {
                return b;
            }
            assert!(Instant::now() < until, "the guest doesn't answer {page}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn confirmed(&self) -> usize {
        self.get("n").parse().unwrap()
    }

    pub fn wait_for(&self, n: usize) {
        let until = Instant::now() + Duration::from_secs(60);
        while self.confirmed() < n {
            assert!(Instant::now() < until, "the guest is stuck before {n}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Up, with all it had confirmed; whether it is the VM that ran as `boot`.
    pub fn assert_up(&self, boot: &str, heard: usize) -> bool {
        let same = self.get("boot") == boot;
        let found: usize = self.get("found").parse().unwrap();
        assert!(same || found >= heard, "{heard} confirmed, {found} found");
        // Past the files read back.
        self.wait_for(heard.max(self.confirmed()) + 3);
        assert_eq!(self.get("bad"), "");
        same
    }

    /// Bring a copy of the running or sleeping app to `phase`.
    pub fn copy_at(&self, phase: Phase) -> Copy {
        let mut copy = Copy {
            _at_work: None,
            d: None,
            heard: None,
        };
        if phase == Phase::None {
            return copy;
        }
        let copies = self.copies();
        for tried in 0.. {
            copy._at_work = Some(copies.prepare(&self.id).unwrap());
            if phase == Phase::Prepared {
                return copy;
            }
            let lock = self.lock();
            let asleep = self.state() == Some(VmLifecycle::Hibernated);
            let lease = asleep.then(|| self.lease());
            let weak = copies.build(&self.id).unwrap();
            copy.d = Some(weak.clone());
            if phase == Phase::Built {
                // Nothing is frozen, so the copy has no use for the lease.
                if let Some(l) = lease.and_then(|l| copies.keep(&self.id, l)) {
                    let lease = self.plat(|p| p.lease.clone());
                    self.rt.block_on(lease.release(&l)).unwrap();
                }
                return copy;
            }
            let d = weak.upgrade().unwrap();
            if asleep {
                d.freeze_asleep().unwrap();
                copy.heard = Some(0);
                assert!(copies.keep(&self.id, lease.unwrap()).is_none());
            } else {
                let heard = self.confirmed();
                let moved = self.with_vm(|vm| there(&lock, &d, &self.recorded(), vm));
                assert_ne!(moved.on, On::Lost, "{moved:?}");
                if let Some(e) = moved.error {
                    assert!(tried < 10, "no move succeeds: {e:#}");
                    self.home(&lock, &d);
                    drop(d);
                    self.end();
                    continue;
                }
                copy.heard = Some(heard);
            }
            if phase == Phase::Moved {
                return copy;
            }
            copy.heard = None;
            d.drop_frozen().unwrap();
            if phase == Phase::Dropped {
                return copy;
            }
            break;
        }
        copy
    }

    /// Have the copy go back now, if that is its phase, and hold the VM's lock over it.
    pub fn returning<T>(&self, phase: Phase, copy: &Copy, op: impl FnOnce() -> T) -> T {
        if phase != Phase::Returning {
            return op();
        }
        let lock = self.lock();
        std::thread::scope(|s| {
            let d = copy.d.as_ref().unwrap().upgrade().unwrap();
            s.spawn(move || self.home(&lock, &d));
            op()
        })
    }

    fn lease(&self) -> jkbase_substrate::FenceToken {
        let lease = self.plat(|p| p.lease.clone());
        let got = lease.acquire(&self.id, "test-host", crate::ha_lease::DISK_LEASE_TTL);
        self.rt.block_on(got).unwrap()
    }

    pub fn fc(&self) -> Option<jkbase_orch::vm::FcProcess> {
        self.plat(|p| p.vms.get(&self.id)?.process())
    }

    /// Whether the VM runs on a copy's live device.
    pub fn on_live(&self) -> bool {
        let d = self.copies().devices(&self.id);
        d.is_some_and(|d| has_open(self.fc().unwrap().pid, d.node()).unwrap())
    }

    pub fn recorded(&self) -> PathBuf {
        let rec = handoff::read_strict(&self.dir.join("run"), &self.id).unwrap();
        rec.loop_dev.unwrap().into()
    }

    pub fn with_vm<T>(&self, f: impl FnOnce(&Vm<'_>) -> T) -> T {
        let run = self.dir.join("run");
        let records = DiskRecords {
            disks: self.plat(|p| p.data_disk.clone()),
            token: self.plat(|p| p.disk_tokens[&self.id].clone()),
            runtime_dir: run.clone(),
            id: self.id.clone(),
            runtime: self.rt.handle().clone(),
        };
        let fc = self.fc().unwrap();
        f(&Vm {
            api: &Api {
                socket: run.join(&self.id).join("firecracker.sock"),
                pid: Some(fc.pid),
            },
            drive_id: "data",
            drive: &DataDrive::default(),
            records: &records,
            held: &crate::disk_moves::held::NotHeld,
            doubt: doubt(fc.pid, fc.starttime),
            budget: pause::BUDGET,
            is_jailed: false,
            at: &self.at,
        })
    }

    /// Whether a self-fence killed the VM: only that ends one without its lock, which the caller has.
    fn fenced(&self, lock: &VmGuard) -> bool {
        self.plat(|p| p.vm_incarnations.current(lock.id()).is_none())
    }

    /// Off the live device, if the VM is on it.
    pub fn home(&self, lock: &VmGuard, d: &CopyDevices) {
        d.drop_frozen().unwrap();
        for tried in 0.. {
            match self.fc() {
                Some(fc) if has_open(fc.pid, d.node()).unwrap() => {}
                _ => return,
            }
            let m = self.with_vm(|vm| back(lock, d, vm));
            if m.on == On::Lost && self.fenced(lock) {
                return;
            }
            assert!(m.on != On::Lost && tried < 20, "{m:?}");
        }
    }

    fn end(&self) {
        if let Some(lease) = self.copies().end(&self.id).unwrap() {
            let l = self.plat(|p| p.lease.clone());
            self.rt.block_on(l.release(&lease)).unwrap();
        }
    }

    /// What became of the copy: exact, refused, or there was none to read.
    pub fn judge(&self, copy: &Copy) -> &'static str {
        let Some(heard) = copy.heard else { return "-" };
        let Some(d) = copy.d.as_ref().and_then(Weak::upgrade) else {
            return "refused";
        };
        let to = self.dir.join("copy.img");
        let read = || -> std::io::Result<()> {
            let from = d.open_frozen().map_err(std::io::Error::other)?;
            let out = std::fs::File::create(&to)?;
            out.set_len((DISK_MB * MB) as u64)?;
            let mut room = vec![0u8; 4 * MB + 4096];
            let skip = room.as_ptr().align_offset(4096);
            let buf = &mut room[skip..skip + 4 * MB];
            for at in (0..(DISK_MB * MB) as u64).step_by(4 * MB) {
                from.read_exact_at(buf, at)?;
                if buf.iter().any(|b| *b != 0) {
                    out.write_all_at(buf, at)?;
                }
            }
            Ok(())
        };
        if let Err(e) = read().and_then(|()| d.still_exact().map_err(std::io::Error::other)) {
            eprintln!("[ops] refused: {e}");
            return "refused";
        }
        real_vm::check(&to, heard);
        let _ = std::fs::remove_file(&to);
        "exact"
    }

    /// End the copy as its driver would. After that nothing of it is left, and a VM that runs has one
    /// loop, which its record names.
    pub fn finish(&self) {
        let lock = self.lock();
        if let Some(d) = self.copies().devices(&self.id) {
            self.home(&lock, &d);
        }
        self.end();
        drop(lock);
        let fc = self.fc();
        let want: Vec<String> = match fc {
            Some(_) => vec![self.recorded().to_string_lossy().into_owned()],
            None => vec![],
        };
        let until = Instant::now() + Duration::from_secs(10);
        while self.loops() != want {
            assert!(Instant::now() < until, "{want:?}, but {:?}", self.loops());
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(fc) = fc {
            assert!(has_open(fc.pid, Path::new(&want[0])).unwrap());
        }
        assert_eq!(self.place.left().unwrap(), Vec::<String>::new());
        assert!(self.copies().leases().is_empty());
        assert!(self.most.load(SeqCst) <= 1, "two Firecrackers at once");
    }
}

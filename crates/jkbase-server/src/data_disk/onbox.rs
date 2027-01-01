//! On-box, real Firecracker: a boot waits until the data disk's last user has let go. A guest
//! writes to its disk, its boot is dropped as a cancelled wake drops it, and the next boot fences
//! the same disk at once. And a wake that can't be committed, of an app's VM and of a database's.
//!
//!   cargo test -p jkbase-server --no-run
//!   sudo env JKB_DATA=/abs/.firecracker JKB_FC_RELEASE=/abs/.firecracker/release-v1.15.1-x86_64 \
//!       <test-bin> --ignored --nocapture --test-threads=1 data_disk::onbox
//!
//! The guest is a static busybox (`/usr/bin/busybox`), so it needs no baselayers and no network.

use super::*;
use crate::platform::{PlatformState, VmLifecycle};
use crate::wake_commit::abort_wake;
use jkbase_orch::vm::{VmConfig, VmInstance};
use jkbase_substrate::{FlockLease, LocalLoop};
use std::time::Instant;
use tokio::sync::Mutex;

const ID: &str = "disk-let-go";

/// Mounts the data disk, notes what an earlier boot left, then writes 1 MiB files with a sync after each.
const INIT: &str = r#"#!/bin/busybox sh
/bin/busybox mount -t devtmpfs dev /dev
/bin/busybox mount -t ext4 /dev/vdb /data && echo "GUEST mounted"
n=$(/bin/busybox ls /data | /bin/busybox wc -l)
echo "GUEST found $n"
while [ $n -lt 1500 ]; do
  /bin/busybox dd if=/dev/urandom of=/data/f$n bs=1M count=1 conv=fsync 2>/dev/null || echo "GUEST write error"
  n=$((n+1))
  [ $((n % 100)) = 0 ] && echo "GUEST wrote $n"
done
echo "GUEST full"
while :; do /bin/busybox sleep 1; done
"#;

fn sh(cmd: &str) -> String {
    let out = std::process::Command::new("sh")
        .args(["-c", cmd])
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The loops bound to `img`, as util-linux sees them.
fn loops(img: &Path) -> Vec<String> {
    let out = sh(&format!("losetup -n -O NAME -j {}", img.display()));
    out.split_whitespace().map(str::to_string).collect()
}

async fn console(vm: &VmInstance, want: &str) -> String {
    let start = Instant::now();
    loop {
        let log = std::fs::read(vm.log_path()).unwrap_or_default();
        let log = String::from_utf8_lossy(&log).into_owned();
        if log.contains(want) {
            return log;
        }
        assert!(
            start.elapsed() < Duration::from_secs(90),
            "no {want:?} in:\n{log}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A directory with the guest's rootfs, and what else a boot needs.
struct Host {
    root: tempfile::TempDir,
    rootfs: PathBuf,
    kernel: PathBuf,
    firecracker: PathBuf,
}

impl Host {
    /// `None` without the test's inputs.
    fn new() -> Option<Self> {
        let var = |k: &str| std::env::var(k).ok().map(PathBuf::from);
        let (Some(fc_data), Some(fc_release)) = (var("JKB_DATA"), var("JKB_FC_RELEASE")) else {
            eprintln!("skip: set JKB_DATA, JKB_FC_RELEASE");
            return None;
        };
        let root = tempfile::Builder::new()
            .prefix("jkb-let-go-")
            .tempdir_in("/var/tmp")
            .unwrap();
        let work = root.path();
        let guest = work.join("guest");
        for d in ["bin", "sbin", "dev", "data"] {
            std::fs::create_dir_all(guest.join(d)).unwrap();
        }
        std::fs::copy("/usr/bin/busybox", guest.join("bin/busybox")).unwrap();
        std::fs::write(guest.join("sbin/init"), INIT).unwrap();
        let rootfs = work.join("rootfs.ext4");
        let made = sh(&format!(
            "chmod 755 {g}/sbin/init && mkfs.ext4 -q -d {g} {r} 32M",
            g = guest.display(),
            r = rootfs.display()
        ));
        assert!(rootfs.exists(), "{made}");
        Some(Self {
            rootfs,
            kernel: fc_data.join("vmlinux.bin"),
            firecracker: fc_release.join("firecracker-v1.15.1-x86_64"),
            root,
        })
    }

    fn config(&self, dev: PathBuf) -> VmConfig {
        VmConfig {
            firecracker_bin: self.firecracker.clone(),
            kernel_path: self.kernel.clone(),
            rootfs_path: self.rootfs.clone(),
            metadata_image_path: None,
            layer_paths: Vec::new(),
            data_disk_path: Some(dev),
            vcpu_count: 1,
            mem_size_mib: 512,
            tap_device: None,
            guest_mac: None,
            guest_ip: None,
            gateway_ip: None,
            vsock_cid: None,
            runtime_cgroup_parent: None,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs KVM + root + a static busybox"]
async fn boot_waits_for_the_disk_onbox() {
    let Some(host) = Host::new() else { return };
    let work = host.root.path();
    let disks = work.join("data-disks");
    let img = disks.join(format!("{ID}.img"));
    let dd: Arc<dyn DataDiskProvider> = Arc::new(LocalLoop::open(&disks).unwrap());
    let ls: Arc<dyn Lease> = Arc::new(FlockLease::open(work.join("leases"), "h").unwrap());
    let config = |dev| host.config(dev);
    let run = work.join("run");
    let launcher = Launcher::without_server(work);

    let t = Instant::now();
    let guard = fence_data_disk(&dd, &ls, "h", ID, 2048, &launcher)
        .await
        .unwrap();
    eprintln!("[let-go] first fence (with mkfs): {:?}", t.elapsed());
    let vm = VmInstance::start(ID, &config(guard.device()), &run)
        .await
        .unwrap();
    let (first, pid) = (guard.device(), vm.pid().unwrap());
    console(&vm, "GUEST wrote 1200").await;

    // What dropping a wake's future does: the VM first, then the guard's fire-and-forget release.
    drop(vm);
    drop(guard);
    let t = Instant::now();
    let guard = loop {
        match fence_data_disk(&dd, &ls, "h", ID, 2048, &launcher).await {
            Ok(g) => break g,
            Err(e) if format!("{e:#}").contains("lease") => {
                tokio::time::sleep(Duration::from_millis(2)).await
            }
            Err(e) => panic!("{e:#}"),
        }
    };
    let bound = loops(&img);
    let alive = crate::adoption::proc_starttime(pid).is_some();
    eprintln!(
        "[let-go] fenced again after {:?}: first {first:?}, now {:?}, bound {bound:?}, old pid {pid} there: {alive}",
        t.elapsed(),
        guard.device()
    );
    let mut vm = VmInstance::start(ID, &config(guard.device()), &run)
        .await
        .unwrap();
    let log = console(&vm, "GUEST found").await;
    eprintln!(
        "[let-go] {:?} after the drop the next guest had mounted; bound {:?}",
        t.elapsed(),
        loops(&img)
    );
    let log = if log.contains("GUEST mounted") {
        console(&vm, "GUEST full").await
    } else {
        log
    };
    vm.stop().await.unwrap();
    guard.release().await;
    while !loops(&img).is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let fsck = sh(&format!("e2fsck -fy {} 2>&1; echo exit $?", img.display()));
    for l in log
        .lines()
        .filter(|l| l.contains("GUEST") || l.contains("EXT4"))
    {
        eprintln!("[let-go] console: {l}");
    }
    let tail: Vec<&str> = fsck
        .lines()
        .take(12)
        .chain(fsck.lines().rev().take(3))
        .collect();
    eprintln!("[let-go] fsck:\n{}", tail.join("\n"));
    assert_eq!(
        bound.len(),
        1,
        "one loop on the disk when the boot goes ahead"
    );
    let marks = [
        "GUEST write error",
        "EXT4-fs error",
        "EXT4-fs warning",
        "JBD2:",
    ];
    assert!(!marks.iter().any(|m| log.contains(m)), "{log}");
    // A killed guest leaves a journal to replay and free counts to redo, nothing else.
    let bad = |l: &&str| l.contains("? yes") || l.starts_with("Inode ") || l.contains("orrupt");
    let bad: Vec<&str> = fsck
        .lines()
        .filter(bad)
        .filter(|l| *l != "Fix? yes")
        .collect();
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The VM booted, writes to its disk, and its project turns out to be gone. Until that VM is dead and
/// its disk free the wake counts as going on; then the next one has the disk, with what was synced.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs KVM + root + a static busybox"]
async fn an_aborted_wake_onbox() {
    let Some(host) = Host::new() else { return };
    let work = host.root.path();
    let disks = work.join("data-disks");
    let dd: Arc<dyn DataDiskProvider> = Arc::new(LocalLoop::open(&disks).unwrap());
    let ls: Arc<dyn Lease> = Arc::new(FlockLease::open(work.join("leases"), "h").unwrap());
    let store = jkbase_control::store::Store::open(&work.join("s.redb")).unwrap();
    let mut plat = PlatformState::for_test(work, store);
    (plat.data_disk, plat.lease) = (dd.clone(), ls.clone());
    let platform = Arc::new(Mutex::new(plat));
    let run = work.join("run");
    let launcher = Launcher::without_server(work);

    for id in ["aborted", "aborted.db"] {
        let img = disks.join(format!("{id}.img"));
        let guard = fence_data_disk(&dd, &ls, "h", id, 2048, &launcher)
            .await
            .unwrap();
        let vm = VmInstance::start(id, &host.config(guard.device()), &run)
            .await
            .unwrap();
        let pid = vm.pid().unwrap();
        console(&vm, "GUEST wrote 200").await;

        let mut plat = platform.lock().await;
        plat.vm_states.insert(id.into(), VmLifecycle::Waking);
        let t = Instant::now();
        abort_wake(plat, id, vm, Some(guard), &run).await;
        eprintln!("[abort] {id}: over after {:?}", t.elapsed());
        assert_eq!(crate::adoption::proc_starttime(pid), None, "{id} runs");
        let state = platform.lock().await.vm_states.get(id).copied();
        assert_eq!(state, Some(VmLifecycle::Waking), "{id}: ended too early");
        crate::wake_vm::no_longer_waking(&mut *platform.lock().await, id);
        {
            let plat = platform.lock().await;
            assert!(!plat.vm_states.contains_key(id) && !plat.disk_tokens.contains_key(id));
        }

        // At once: neither lease nor loop is left.
        let guard = fence_data_disk(&dd, &ls, "h", id, 2048, &launcher)
            .await
            .unwrap();
        assert_eq!(loops(&img).len(), 1, "{id}");
        let mut vm = VmInstance::start(id, &host.config(guard.device()), &run)
            .await
            .unwrap();
        let log = console(&vm, "GUEST found").await;
        let found = log.lines().find_map(|l| l.split_once("GUEST found "));
        let found: u32 = found.unwrap().1.trim().parse().unwrap();
        eprintln!("[abort] {id}: the next guest found {found}");
        assert!(found >= 200, "{log}");
        assert!(!log.contains("EXT4-fs error"), "{log}");
        vm.stop().await.unwrap();
        guard.release().await;
        while !loops(&img).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

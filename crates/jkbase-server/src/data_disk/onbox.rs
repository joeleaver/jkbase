//! On-box, real Firecracker: a boot waits until the data disk's last user has let go. A guest
//! writes to its disk, its boot is dropped as a cancelled wake drops it, and the next boot fences
//! the same disk at once.
//!
//!   cargo test -p jkbase-server --no-run
//!   sudo env JKB_DATA=/abs/.firecracker JKB_FC_RELEASE=/abs/.firecracker/release-v1.15.1-x86_64 \
//!       <test-bin> --ignored --nocapture boot_waits_for_the_disk_onbox
//!
//! The guest is a static busybox (`/usr/bin/busybox`), so it needs no baselayers and no network.

use super::*;
use jkbase_orch::vm::{VmConfig, VmInstance};
use jkbase_substrate::{FlockLease, LocalLoop};
use std::time::Instant;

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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs KVM + root + a static busybox"]
async fn boot_waits_for_the_disk_onbox() {
    let var = |k: &str| std::env::var(k).ok().map(PathBuf::from);
    let (Some(fc_data), Some(fc_release)) = (var("JKB_DATA"), var("JKB_FC_RELEASE")) else {
        eprintln!("skip: set JKB_DATA, JKB_FC_RELEASE");
        return;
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

    let disks = work.join("data-disks");
    let img = disks.join(format!("{ID}.img"));
    let dd: Arc<dyn DataDiskProvider> = Arc::new(LocalLoop::open(&disks).unwrap());
    let ls: Arc<dyn Lease> = Arc::new(FlockLease::open(work.join("leases"), "h").unwrap());
    let config = |dev: PathBuf| VmConfig {
        firecracker_bin: fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: fc_data.join("vmlinux.bin"),
        rootfs_path: rootfs.clone(),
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
    };
    let run = work.join("run");

    let t = Instant::now();
    let guard = fence_data_disk(&dd, &ls, "h", ID, 2048).await.unwrap();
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
        match fence_data_disk(&dd, &ls, "h", ID, 2048).await {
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

//! The same with a real Firecracker, whose guest is a static busybox: no network, no layers.

pub(crate) mod silence;

use super::*;
use jkbase_orch::vm::{VmConfig, VmInstance};
use silence::Silent;

/// Files the guest writes in turn.
const FILES: usize = 40;

/// Writes 256 KiB of one number, eight bytes a line, syncs, and only then says so. Reads another file back past its own
/// cache each time. Two writers that never sync keep the disk busy.
const INIT: &str = r#"#!/bin/busybox sh
/bin/busybox mount -t devtmpfs dev /dev
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t ext4 /dev/vdb /data && echo "GUEST mounted"
for f in /data/f*; do [ -f $f ] && echo "GUEST found ${f#/data/f} "$(/bin/busybox uniq $f); done
noise() { while :; do /bin/busybox dd if=/dev/urandom of=/data/noise$1 bs=64k count=160 2>/dev/null; done; }
noise 1 & noise 2 &
if [ -f /data/hard ]; then
  /bin/busybox mount -t sysfs sys /sys
  for i in 3 4 5 6 7 8; do noise $i & done
  # How long it stood still, by its own clock. With nothing of it on a disk, and no process started: that
  # would wait for memory, and so for a disk.
  /bin/busybox cp /bin/busybox /dev/busybox
  /dev/busybox mkfifo /dev/never
  /dev/busybox touch /dev/still
  /dev/busybox cat > /dev/tick <<'EOF'
/dev/busybox renice -n -20 -p $$
exec 3<>/dev/never
was=0
while :; do
  read -t 0.01 x <&3
  read now _ < /proc/uptime
  case $now in 0.*) continue;; esac
  now=${now%.*}${now#*.}
  [ $was -gt 0 ] && [ $((now - was)) -ge 5 ] && echo "GUEST still $was $now" >> /dev/still
  was=$now
done
EOF
  /dev/busybox sh /dev/tick &
  said=0
  while :; do
    now=$(/dev/busybox wc -l < /dev/still)
    /dev/busybox head -n $now /dev/still | /dev/busybox tail -n +$((said + 1)); said=$now
    read now _ < /proc/uptime; echo "GUEST time $now"
    # The requests that its disk hasn't answered: reads, writes.
    read r w < /sys/block/vdb/inflight; echo "GUEST waits $r $w"; /dev/busybox usleep 500000
  done &
  for d in vda vdb; do while :; do /bin/busybox dd if=/dev/$d of=/dev/null bs=64k iflag=direct 2>/dev/null; done & done
fi
n=1
while :; do
  /bin/busybox yes $(/bin/busybox printf %07d $n) | /bin/busybox head -c 262144 > /data/f$((n % 40)) && /bin/busybox sync && echo "GUEST ok $n" || echo "GUEST error"
  if [ $n -gt 40 ]; then
    o=$((n - 20))
    echo 3 > /proc/sys/vm/drop_caches
    [ "$(/bin/busybox uniq /data/f$((o % 40)))" = $(/bin/busybox printf %07d $o) ] || echo "GUEST stale $o"
  fi
  n=$((n+1))
done
"#;

pub(crate) fn sh(cmd: &str) -> String {
    let out = std::process::Command::new("sh")
        .args(["-c", cmd])
        .output()
        .unwrap();
    String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
}

/// The last number the guest said is on its disk.
pub(crate) fn confirmed(log: &Path) -> usize {
    let log = std::fs::read(log).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    // Cut off within its number, a line would tell of another.
    let lines = log.split_inclusive(['\r', '\n']).rev();
    let mut whole = lines.filter(|l| l.ends_with(['\r', '\n']));
    let last = whole.find_map(|l| l.trim().strip_prefix("GUEST ok ")?.parse().ok());
    last.unwrap_or(0)
}

pub(crate) fn wait_for(log: &Path, n: usize) {
    if let Err(s) = heard_within(log, n, Duration::from_secs(60)) {
        let (said, dir) = (&s.said, s.dir.display());
        panic!("the guest is silent: {said}. What was seen of it is in {dir}");
    }
}

/// Until `n` is confirmed, or what is kept of the guest otherwise.
pub(crate) fn heard_within(log: &Path, n: usize, time: Duration) -> Result<(), Silent> {
    let until = Instant::now() + time;
    let mut last = (confirmed(log), Instant::now());
    while last.0 < n {
        if Instant::now() >= until {
            let mut s = Silent::kept(log, last.0);
            let quiet = last.1.elapsed();
            s.said = format!(
                "{} of {n} confirmed, the last {quiet:.1?} ago; {}",
                last.0, s.said
            );
            return Err(s);
        }
        std::thread::sleep(Duration::from_millis(5));
        let now = confirmed(log);
        if now > last.0 {
            last = (now, Instant::now());
        }
    }
    Ok(())
}

/// `img`, as after a power cut, is a sound filesystem with everything confirmed by `n`. It is this
/// test's own guest, so its filesystem may be read here.
pub(crate) fn check(img: &Path, n: usize) {
    let (said, wrong) = look(img, n);
    assert!(wrong.is_empty(), "{n} confirmed, but {wrong:?}\n{said}");
}

/// What the tools say of `img`, and all that is wrong with it by [`check`]'s measure. Replays its journal.
pub(crate) fn look(img: &Path, n: usize) -> (String, Vec<String>) {
    let i = img.display();
    let replayed = sh(&format!("e2fsck -E journal_only -y {i}"));
    let fsck = sh(&format!("e2fsck -fn {i}; echo exit $?"));
    let has = |slot: usize| {
        let cmd = format!("debugfs -R 'cat /f{slot}' {i} 2>/dev/null | uniq");
        // One number throughout, or the file was being written.
        sh(&cmd).trim().parse::<usize>().ok()
    };
    let files: Vec<_> = (0..FILES).map(has).collect();
    let mut wrong = lacks(&files, n);
    if !fsck.contains("exit 0") {
        wrong.insert(0, "e2fsck finds errors".into());
    }
    let ls = sh(&format!("debugfs -R 'ls -l' {i}"));
    let said = format!("{replayed}\n{fsck}\n{ls}\nf0 to f39: {files:?}\nwrong: {wrong:?}\n");
    (said, wrong)
}

/// The same of a disk that a guest was started on: what it found there, before it wrote.
pub(crate) fn check_found(log: &Path, n: usize) {
    let log = String::from_utf8_lossy(&std::fs::read(log).unwrap()).into_owned();
    let mut files = vec![None; FILES];
    for l in log.lines() {
        let Some(l) = l.trim().strip_prefix("GUEST found ") else {
            continue;
        };
        let (slot, has) = l.split_once(' ').unwrap_or((l, ""));
        files[slot.parse::<usize>().unwrap()] = has.trim().parse().ok();
    }
    let wrong = lacks(&files, n);
    assert!(wrong.is_empty(), "{n} confirmed, but {wrong:?}");
}

/// Each of `files`, by slot, that isn't what was confirmed by `n`.
fn lacks(files: &[Option<usize>], n: usize) -> Vec<String> {
    let last = files.iter().flatten().max().map_or(n, |last| n.max(*last));
    // All before it were synced; only the one after it may be half written.
    let wrong = (last + 2 - FILES..=last).filter(|k| files[k % FILES] != Some(*k));
    let named = wrong.map(|k| match files[k % FILES] {
        Some(has) => format!("f{} has {has}, not {k}", k % FILES),
        None => format!("f{} is missing or mixed, not {k}", k % FILES),
    });
    named.collect()
}

/// A VM at work on a 256 MiB disk.
pub(crate) struct Real {
    // First to go: a Firecracker that outlives its test is killed before its disk is cleaned up.
    pub vm: VmInstance,
    pub s: Scratch,
    /// The loop it was started on.
    pub on: PathBuf,
    pub log: PathBuf,
    pub rt: tokio::runtime::Runtime,
}

/// The guest's rootfs in `dir`, which is returned, and its empty disk at `img`.
pub(crate) fn make(dir: &Path, img: &Path) -> PathBuf {
    let (root, rootfs) = (dir.join("guest"), dir.join("rootfs.ext4"));
    for d in ["bin", "sbin", "dev", "data", "proc", "sys"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    std::fs::copy("/usr/bin/busybox", root.join("bin/busybox")).unwrap();
    std::fs::write(root.join("sbin/init"), INIT).unwrap();
    let (r, i) = (root.display(), img.display());
    let made = sh(&format!(
        "chmod 755 {r}/sbin/init && mkfs.ext4 -q -d {r} {} 32M && truncate -s 256M {i} && mkfs.ext4 -q -F {i} && echo made",
        rootfs.display()
    ));
    assert!(made.contains("made"), "{made}");
    rootfs
}

/// `None` where the variables aren't set.
pub(crate) fn boot(tag: &str) -> Option<Real> {
    if ["JKB_DATA", "JKB_FC_RELEASE"]
        .iter()
        .any(|k| std::env::var_os(k).is_none())
    {
        eprintln!("skip: set JKB_DATA, JKB_FC_RELEASE");
        return None;
    }
    let s = Scratch::new(tag);
    make(&s.dir, &s.img);
    let on = losetup(&s.img);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let vm = rt.block_on(start(&s, &on, "run"));
    let log = vm.log_path().to_path_buf();
    wait_for(&log, FILES + 5);
    Some(Real { vm, s, on, log, rt })
}

/// Start the guest that [`boot`] made on the disk at `on`, with its own files in `run`.
pub(crate) async fn start(s: &Scratch, on: &Path, run: &str) -> VmInstance {
    let var = |k: &str| PathBuf::from(std::env::var(k).unwrap());
    let config = VmConfig {
        firecracker_bin: silence::firecracker_in(&s.dir),
        kernel_path: var("JKB_DATA").join("vmlinux.bin"),
        rootfs_path: s.dir.join("rootfs.ext4"),
        metadata_image_path: None,
        layer_paths: Vec::new(),
        data_disk_path: Some(on.into()),
        vcpu_count: 1,
        mem_size_mib: 256,
        tap_device: None,
        guest_mac: None,
        guest_ip: None,
        gateway_ip: None,
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let started = VmInstance::start(&s.id, &config, &s.dir.join(run)).await;
    started.unwrap()
}

#[test]
#[ignore = "on-box: needs KVM + root + a static busybox"]
fn real_vm_moves_there_and_back() {
    let Some(real) = boot("vm") else { return };
    let Real {
        mut vm,
        s,
        mut on,
        log,
        rt,
    } = real;
    let i = s.img.display();

    let lock = VmLocks::default().try_lock(&s.id).unwrap();
    let (mut out, mut home, mut tried) = (vec![], vec![], 0);
    let want = rounds(10);
    while out.len() < want {
        tried += 1;
        assert!(tried < 3 * want, "too many moves fail");
        let told = Told::default();
        let d = s.devices();
        let to = Vm {
            api: &vm.api(),
            drive_id: "data",
            drive: &vm.data_drive(),
            records: &told,
            held: &crate::disk_moves::held::NotHeld,
            doubt: Doubt::new(s.dir.join("doubt"), "real"),
            budget: pause::BUDGET,
            is_jailed: false,
            at: &|_| {},
        };
        let heard = confirmed(&log);
        let m = there(&lock, &d, &on, &to);
        assert_ne!(m.on, On::Lost, "{m:?}");
        let copied = m.error.is_none();
        if copied {
            wait_for(&log, heard + 3);
            let copy = s.dir.join("copy.img");
            std::fs::write(&copy, read_frozen(&d, 256 * MB)).unwrap();
            d.still_exact().unwrap();
            check(&copy, heard);
            out.push(ms(&m));
        } else {
            eprintln!("[disk-moves] no copy: {:#}", m.error.unwrap());
        }
        d.drop_frozen().unwrap();
        if m.on == On::New {
            loop {
                let m = back(&lock, &d, &to);
                assert_ne!(m.on, On::Lost, "{m:?}");
                if m.on == On::New {
                    home.push(ms(&m));
                    break;
                }
                eprintln!("[disk-moves] back again: {:#}", m.error.unwrap());
            }
            on = d.loop_dev().to_path_buf();
        }
        s.free(d);
        wait_for(&log, confirmed(&log) + 3);
    }
    worst("Firecracker, there", out);
    worst("Firecracker, back", home);
    rt.block_on(vm.stop()).unwrap();
    let heard = confirmed(&log);
    let until = Instant::now() + Duration::from_secs(10);
    while !sh(&format!("losetup -j {i}")).trim().is_empty() {
        assert!(Instant::now() < until, "a loop is left");
        std::thread::sleep(Duration::from_millis(5));
    }
    check(&s.img, heard);
    let log = String::from_utf8_lossy(&std::fs::read(&log).unwrap()).into_owned();
    for bad in ["GUEST stale", "GUEST error", "I/O error", "EXT4-fs error"] {
        assert!(!log.contains(bad), "{bad}");
    }
    eprintln!("[disk-moves] the guest confirmed {heard} files, none lost or stale; {tried} tries");
}

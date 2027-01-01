//! The runtime jail on a real VM (`src/vm/jailed.rs`): boots, sleeps, wakes on another loop device
//! as another uid, is adopted, snapshotted by way of RAM and stopped. The limits on CPU, processes and memory are run into, not
//! read; the one on a file's size is only read back (by the start itself).
//!
//! Needs root, /dev/kvm and the `.firecracker` assets. On a test machine only:
//!   cargo build -p jkbase-orch --example jailed_vm_smoke
//!   sudo ./target/debug/examples/jailed_vm_smoke <.firecracker dir> <work dir, not on tmpfs> [parent cgroup]
//! The parent cgroup is for a machine other people use too: one in a slice of its own.

use anyhow::{Context, Result, ensure};
use jkbase_orch::vm::snapshot::Room;
use jkbase_orch::vm::{ApiSocket, JailConfig, VmConfig, VmInstance, reap_jail};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const TAP: &str = "jksmoke0";
const UIDS: [u32; 2] = [200_002, 200_003];

fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(cmd).args(args).output()?;
    ensure!(
        out.status.success(),
        "{cmd} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Run `script` inside the VM's cgroup, as a process the VMM had started would be.
fn in_cgroup(leaf: &Path, script: &str) -> Result<std::process::ExitStatus> {
    let enter = format!("echo $$ > {}/cgroup.procs; {script}", leaf.display());
    Ok(Command::new("bash")
        .args(["-c", &enter])
        .stderr(std::process::Stdio::null())
        .status()?)
}

fn tap_for(uid: u32) -> Result<()> {
    let _ = run("ip", &["link", "del", TAP]);
    let uid = uid.to_string();
    run(
        "ip",
        &["tuntap", "add", "dev", TAP, "mode", "tap", "user", &uid],
    )?;
    run("ip", &["link", "set", TAP, "up"]).map(drop)
}

fn cpu_usec(leaf: &Path) -> Result<u64> {
    std::fs::read_to_string(leaf.join("cpu.stat"))?
        .lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .context("no usage_usec")?
        .parse()
        .map_err(Into::into)
}

/// P0-JAIL-6: the filter on the VMM's own sockets and, once its guest runs, Firecracker's. This program
/// runs behind none.
fn filtered(vm: &VmInstance) -> Result<()> {
    let pid = vm.pid().context("no pid")?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let count = status
        .lines()
        .find_map(|l| l.strip_prefix("Seccomp_filters:"));
    let count: u32 = count.context("no count of filters")?.trim().parse()?;
    println!("seccomp filters: {count}");
    ensure!(count >= 2, "not both filters are on");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let mut args = std::env::args().skip(1).map(PathBuf::from);
    let assets = args.next().context("which .firecracker dir?")?;
    let work = args.next().context("which work dir?")?;
    let parent = args.next().unwrap_or("jkbase-jail-smoke".into());
    std::fs::create_dir(&work).context("the work dir must be new: it is deleted at the end")?;
    let result = smoke(&assets, &work, &parent).await;
    // Whatever happened, nothing stays behind.
    for uid in UIDS {
        let _ = reap_jail(
            "smoke",
            &fc(&assets),
            &jail(&assets, &work, &parent, uid),
            &work.join("run"),
        )
        .await;
    }
    let _ = run("ip", &["link", "del", TAP]);
    let image = work.join("data.ext4");
    for line in run("losetup", &["-j", image.to_str().unwrap()])
        .unwrap_or_default()
        .lines()
    {
        let _ = run("losetup", &["-d", line.split(':').next().unwrap()]);
    }
    let _ = std::fs::remove_dir(Path::new("/sys/fs/cgroup").join(parent));
    std::fs::remove_dir_all(&work)?;
    result?;
    println!("PASS");
    Ok(())
}

fn fc(assets: &Path) -> PathBuf {
    assets.join("release-v1.15.1-x86_64/firecracker-v1.15.1-x86_64")
}

fn jail(assets: &Path, work: &Path, parent: &Path, uid: u32) -> JailConfig {
    JailConfig {
        jailer_bin: assets.join("release-v1.15.1-x86_64/jailer-v1.15.1-x86_64"),
        id: "smoke".into(),
        uid,
        chroot_base: work.join("jail"),
        cgroup_mount: "/sys/fs/cgroup".into(),
        parent_cgroup: parent.to_string_lossy().into(),
        api_socket: ApiSocket::Named("smoke".into()),
        memory_max_bytes: (128 + 128) << 20,
        swap_max_bytes: 64 << 20,
        cpu_max: "50000 100000".into(),
        pids_max: 32,
        ram_snapshots: true,
    }
}

fn limit(leaf: &Path, name: &str) -> Result<u64> {
    let said = std::fs::read_to_string(leaf.join(name))?;
    said.trim()
        .parse()
        .with_context(|| format!("{name}: {said:?}"))
}

/// A snapshot by way of RAM into `to`, of a VM that is resumed while it is copied. Slept through to the
/// end if `sleep`, or else the copy is only for show.
async fn by_way_of_ram(vm: &mut VmInstance, leaf: &Path, to: &Path, sleep: bool) -> Result<()> {
    let usual = limit(leaf, "memory.max")?;
    std::fs::create_dir_all(to)?;
    vm.pause().await?;
    ensure!(vm.takes_ram_snapshot(), "it has no RAM for a snapshot");
    let room = Room::reserve(128).context("this machine is short of memory")?;
    let staged = vm.snapshot_into_ram(room).await?;
    let raised = limit(leaf, "memory.max")?;
    ensure!(raised == usual + ((128 + 64) << 20), "raised to {raised}");
    if !sleep {
        vm.resume().await?;
    }
    let dir = to.to_path_buf();
    tokio::task::spawn_blocking(move || staged.copy_to(&dir, &AtomicBool::new(false))).await??;
    ensure!(limit(leaf, "memory.max")? == usual, "it stays raised");
    ensure!(std::fs::metadata(to.join("mem"))?.len() == 128 << 20);
    if sleep {
        vm.end_paused(None, 128).await?;
    }
    Ok(())
}

async fn smoke(assets: &Path, work: &Path, parent: &Path) -> Result<()> {
    // Copies of our own: they are linked into the jail, and must be root's and on its filesystem.
    let copy = |name: &str| -> Result<PathBuf> {
        let to = work.join(name);
        std::fs::copy(assets.join(name), &to).with_context(|| format!("copy {name}"))?;
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o444))?;
        Ok(to)
    };
    let (kernel, rootfs) = (copy("vmlinux.bin")?, copy("bionic.rootfs.ext4")?);
    let image = work.join("data.ext4");
    std::fs::File::create(&image)?.set_len(16 << 20)?;
    let image = image.to_str().unwrap();
    run("mkfs.ext4", &["-F", "-q", image])?;
    let config = |dev: &str| VmConfig {
        firecracker_bin: fc(assets),
        kernel_path: kernel.clone(),
        rootfs_path: rootfs.clone(),
        metadata_image_path: None,
        layer_paths: vec![],
        data_disk_path: Some(dev.into()),
        vcpu_count: 1,
        mem_size_mib: 128,
        tap_device: Some(TAP.into()),
        guest_mac: Some("AA:FC:00:00:00:02".into()),
        guest_ip: None,
        gateway_ip: None,
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let runtime = work.join("run");
    let snap = work.join("snap");
    let leaf = Path::new("/sys/fs/cgroup").join(parent).join("smoke");
    let chroot = work.join("jail/firecracker-v1.15.1-x86_64/smoke/root");

    let dev = run("losetup", &["--find", "--show", image])?;
    tap_for(UIDS[0])?;
    let first = jail(assets, work, parent, UIDS[0]);
    let vm = VmInstance::start_jailed("smoke", &config(&dev), &first, &runtime).await?;
    let pid = vm.pid().context("no pid")?;
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    for key in ["Uid:", "CapEff:", "NoNewPrivs:", "Seccomp:"] {
        println!("{}", status.lines().find(|l| l.starts_with(key)).unwrap());
    }
    ensure!(
        status.contains("CapEff:\t0000000000000000"),
        "it has capabilities"
    );
    ensure!(status.contains("Seccomp:\t2"), "it has no seccomp filter");
    filtered(&vm)?;
    let root = std::fs::read_link(format!("/proc/{pid}/root"))?;
    ensure!(root == Path::new("/"), "unexpected root {}", root.display());
    ensure!(
        !Path::new(&format!("/proc/{pid}/root/etc")).exists(),
        "it sees the host's files"
    );

    ensure!(chroot.exists(), "the chroot isn't where this test looks");
    let uid = UIDS[0].to_string();
    let dirs = [
        "",
        "run",
        "run/smoke",
        "dev",
        "dev/net",
        "drives",
        "snap",
        "snap/ram",
    ];
    for dir in dirs.map(|d| chroot.join(d)) {
        let as_uid = ["--reuid", &uid, "--regid", &uid, "--clear-groups"];
        let made = Command::new("setpriv")
            .args(as_uid)
            .args(["bash", "-c", "! : > new"])
            .current_dir(&dir)
            .output()?;
        ensure!(made.status.success(), "its uid can write {}", dir.display());
    }

    // Boots by itself: the guest uses all the CPU it gets at first.
    let (cpu, at) = (cpu_usec(&leaf)?, std::time::Instant::now());
    let busy = in_cgroup(&leaf, "timeout 4 bash -c 'while :; do :; done'")?;
    println!("busy loop: {busy}");
    let share = (cpu_usec(&leaf)? - cpu) as f64 / at.elapsed().as_micros() as f64;
    println!("cpu share under load: {share:.2} (limit 0.50)");
    ensure!((0.35..0.56).contains(&share), "cpu.max doesn't hold");

    // `bash` starts sleeps until the fork is refused.
    let script = "n=0; while [ $n -lt 64 ]; do sleep 3 & n=$((n+1)); done; exit 7";
    let forks = in_cgroup(&leaf, script)?;
    let events = std::fs::read_to_string(leaf.join("pids.events"))?;
    println!("64 processes: {forks}, pids.events {}", events.trim());
    ensure!(!events.contains("max 0"), "pids.max doesn't hold");
    tokio::time::sleep(Duration::from_secs(4)).await;

    // The hog, not the VM, is the largest process, so the OOM killer takes it.
    let hog = in_cgroup(&leaf, "head -c 400M /dev/zero | tail > /dev/null")?;
    let events = std::fs::read_to_string(leaf.join("memory.events"))?;
    println!("400 MB: {hog}, memory.events {}", events.replace('\n', " "));
    ensure!(!events.contains("oom_kill 0"), "memory.max doesn't hold");
    ensure!(
        Path::new(&format!("/proc/{pid}/root")).exists(),
        "the VM died"
    );

    // A server restart: the process stays, its handle is gone.
    let started: u64 = std::fs::read_to_string(format!("/proc/{pid}/stat"))?
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().nth(19)?.parse().ok())
        .context("no start time")?;
    std::mem::forget(vm);
    let later = JailConfig {
        memory_max_bytes: 300 << 20,
        ..first.clone()
    };
    let wrong = JailConfig {
        uid: UIDS[1],
        ..first.clone()
    };
    let adopt =
        |j: &JailConfig, at| VmInstance::adopt_jailed("smoke", &fc(assets), j, &runtime, pid, at);
    ensure!(adopt(&wrong, started).is_err(), "adopted as another uid");
    ensure!(
        adopt(&first, started + 1).is_err(),
        "adopted another process"
    );
    // As a server leaves it that dies during a snapshot.
    let ram = chroot.join("snap/ram/mem");
    std::fs::write(&ram, [1; 1 << 20])?;
    std::mem::forget(adopt(&later, started)?);
    ensure!(std::fs::metadata(&ram)?.len() == 0, "leftovers stay in RAM");
    ensure!(limit(&leaf, "memory.max")? == 300 << 20, "not its limit");
    let mut vm = adopt(&first, started)?;
    by_way_of_ram(&mut vm, &leaf, &work.join("called-off"), false).await?;
    println!("snapshotted into RAM, and went on");
    vm.hibernate(&snap, 128).await?;
    ensure!(!leaf.exists(), "the cgroup is still there");
    ensure!(!chroot.exists(), "the chroot is still there");
    println!("adopted, then asleep");

    let other = run("losetup", &["--find", "--show", image])?;
    run("losetup", &["-d", &dev])?;
    ensure!(dev != other, "the same loop device again");
    tap_for(UIDS[1])?;
    let second = jail(assets, work, parent, UIDS[1]);
    let (state, mem) = (snap.join("snapshot"), snap.join("mem"));
    let mut vm =
        VmInstance::restore_jailed("smoke", &config(&other), &second, &runtime, &state, &mem)
            .await?;
    filtered(&vm)?;
    let before = cpu_usec(&leaf)?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let after = cpu_usec(&leaf)?;
    let alive = std::fs::read_to_string(leaf.join("cgroup.procs"))?;
    ensure!(!alive.trim().is_empty(), "it died after waking");
    ensure!(after > before, "it doesn't run after waking");
    println!(
        "awake on {other} as uid {}, cpu {before} -> {}",
        UIDS[1], after
    );
    vm.hibernate(&snap, 128).await?;
    let mut vm =
        VmInstance::restore_jailed("smoke", &config(&other), &second, &runtime, &state, &mem)
            .await?;
    println!("slept and woke again");
    let from_ram = work.join("from-ram");
    by_way_of_ram(&mut vm, &leaf, &from_ram, true).await?;
    for file in [&state, &mem] {
        let meta = std::fs::metadata(file)?;
        let is = (meta.uid(), meta.gid(), meta.mode() & 0o777);
        ensure!(is == (0, 0, 0o600), "{} is {is:?}", file.display());
    }
    let (state, mem) = (from_ram.join("snapshot"), from_ram.join("mem"));
    let mut vm =
        VmInstance::restore_jailed("smoke", &config(&other), &second, &runtime, &state, &mem)
            .await?;
    println!("slept by way of RAM and woke");

    // What a taken-over VMM may do to its own chroot must not reach a file outside.
    let victim = work.join("victim");
    std::fs::create_dir_all(&victim)?;
    std::fs::write(victim.join("firecracker.sock"), "another VM's")?;
    std::fs::rename(chroot.join("run"), chroot.join("run.old"))?;
    std::os::unix::fs::symlink(&victim, chroot.join("run"))?;
    vm.stop().await?;
    ensure!(
        victim.join("firecracker.sock").exists(),
        "stop followed the link"
    );
    ensure!(!chroot.exists() && !leaf.exists(), "something stayed");
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    ensure!(!mounts.contains("smoke/root/snap/ram"), "still mounted");
    println!("stopped, nothing left, link not followed");
    Ok(())
}

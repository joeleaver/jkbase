//! The machine for the pass: refused if it isn't free, made ready, and put back.

use super::{input, platform};
use crate::tap::{assert_mail_fence, setup_tap, slot_identity};
use crate::vm_identity::VmRole;
use crate::vm_launch::Launcher;
use jkbase_control::store::Store;
use jkbase_orch::vm::VmConfig;
use std::net::UdpSocket;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Says that a directory is a run's own, so that cleaning up after it is safe.
const OURS: &str = "made-by-the-mail-onbox-pass";
const NETNS: &str = "jkonbox";
/// Somebody the host can route to: in a network namespace, so packets are forwarded.
const OUTSIDE: &str = "10.99.77.2";
/// The slots the pass uses are the first ones.
const TAPS: [&str; 3] = ["tap0", "tap1", "tap2"];
/// What makes the machine as open as a host may be, so that only the fence refuses.
const OPEN: [&str; 3] = [
    "INPUT -i jkbr0 -j ACCEPT",
    "FORWARD -i jkbr0 -j ACCEPT",
    "FORWARD -o jkbr0 -j ACCEPT",
];

fn output(command: &str) -> (bool, String) {
    let mut words = command.split(' ');
    let out = Command::new(words.next().unwrap())
        .args(words)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("{command}: {e}"));
    let all = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&all).into_owned(),
    )
}

fn run(command: &str) {
    let (ok, said) = output(command);
    assert!(ok, "{command}: {said}");
}

fn rules() -> String {
    [
        "iptables-save",
        "ebtables -t filter -L",
        "ebtables -t nat -L",
    ]
    .map(|c| {
        let (ok, said) = output(c);
        assert!(ok, "{c}: {said}");
        said
    })
    .join("\n")
}

/// Everything that says somebody's jkbase, or its VMs, are on this machine.
fn in_the_way() -> Vec<String> {
    let mut found = Vec::new();
    for path in [
        "/var/jkbase",
        "/etc/systemd/system/jkbase.service",
        "/sys/fs/cgroup/jkbase-mail",
        "/sys/fs/cgroup/jkbase-runtime",
        "/sys/fs/cgroup/jkbase-build",
        "/sys/class/net/jkbr0",
        "/sys/class/net/jkbuild0",
        "/run/netns/jkonbox",
    ] {
        if Path::new(path).exists() {
            found.push(path.to_string());
        }
    }
    for net in std::fs::read_dir("/sys/class/net").unwrap().flatten() {
        let name = net.file_name().to_string_lossy().into_owned();
        if name.starts_with("tap") || name.starts_with("jk") {
            found.push(format!("network device {name}"));
        }
    }
    let rules = rules();
    let rule = |l: &&str| l.contains("JK") || l.contains("jkb") || l.contains("172.16.0.");
    found.extend(rules.lines().filter(rule).map(|l| format!("rule {l}")));
    for p in std::fs::read_dir("/proc").unwrap().flatten() {
        let comm = std::fs::read_to_string(p.path().join("comm")).unwrap_or_default();
        if comm.starts_with("firecracker") || comm.starts_with("jkbase-server") {
            // The test program has a hash in its name.
            if p.file_name().to_string_lossy() != std::process::id().to_string() {
                found.push(format!("process {} {}", p.path().display(), comm.trim()));
            }
        }
    }
    let (_, routes) = output("ip route");
    let taken = |l: &&str| l.starts_with("172.16.0.") || l.starts_with("10.99.77.");
    found.extend(routes.lines().filter(taken).map(|l| format!("route {l}")));
    found
}

pub(super) struct World {
    data: PathBuf,
    forwarding: String,
}

impl Drop for World {
    fn drop(&mut self) {
        clean(&self.data);
        let _ = std::fs::write("/proc/sys/net/ipv4/ip_forward", &self.forwarding);
    }
}

impl World {
    pub(super) fn new(data: &Path) -> Self {
        // SAFETY: no arguments, can't fail.
        assert_eq!(unsafe { libc::geteuid() }, 0, "needs root");
        assert!(Path::new("/dev/kvm").exists(), "needs KVM");
        let found = in_the_way();
        assert!(found.is_empty(), "not a free machine: {found:#?}");
        assert!(data.is_absolute() && !data.exists(), "{data:?} is there");
        let forwarding = std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward").unwrap();
        std::fs::create_dir_all(data).unwrap();
        std::fs::write(data.join(OURS), "").unwrap();
        // From here on dropping it puts everything back.
        let world = Self {
            data: data.into(),
            forwarding,
        };

        // Copies: the jail links them, so they must be on its filesystem and root's.
        let copy = |from: &Path, to: PathBuf, mode: u32| {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(from, &to).unwrap_or_else(|e| panic!("{}: {e}", from.display()));
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let fc = input("JKB_FC");
        let jailer = "jailer-v1.15.1-x86_64";
        copy(&fc, data.join("fc/firecracker-v1.15.1-x86_64"), 0o755);
        copy(
            &fc.with_file_name(jailer),
            data.join("fc").join(jailer),
            0o755,
        );
        copy(&input("JKB_KERNEL"), data.join("vmlinux"), 0o444);
        copy(&input("JKB_ROOTFS"), data.join("rootfs.ext4"), 0o444);
        let store = input("JKB_BASELAYERS");
        let manifest = std::fs::read_to_string(store.join("platform.json")).unwrap();
        for layer in std::fs::read_dir(&store).unwrap().flatten() {
            let name = layer.file_name().into_string().unwrap();
            if name == "platform.json" || manifest.contains(&name) {
                copy(&layer.path(), data.join("baselayers").join(&name), 0o444);
            }
        }

        run("ip link add jkbr0 type bridge");
        run("ip addr add 172.16.0.1/24 dev jkbr0");
        run("ip link set jkbr0 up");
        run(&format!("ip netns add {NETNS}"));
        run(&format!(
            "ip link add jkonbox0 type veth peer name eth0 netns {NETNS}"
        ));
        run("ip addr add 10.99.77.1/24 dev jkonbox0");
        run("ip link set jkonbox0 up");
        run(&format!("ip -n {NETNS} addr add {OUTSIDE}/24 dev eth0"));
        run(&format!("ip -n {NETNS} link set eth0 up"));
        run(&format!("ip -n {NETNS} route add default via 10.99.77.1"));
        std::fs::write("/proc/sys/net/ipv4/ip_forward", "1").unwrap();
        for rule in OPEN {
            run(&format!("iptables -w -I {rule}"));
        }
        world
    }

    /// Whether a rule of the mail fence names the slot of `ip`.
    pub(super) fn mail_rules(&self, ip: &str) -> bool {
        let (_, l3) = output("iptables-save -t mangle");
        let (_, l2) = output("ebtables -t nat -L");
        l3.contains(&format!("{ip}/32")) || l2.contains(&format!("-i {} ", self.tap(ip)))
    }

    /// The loop devices on `image`.
    pub(super) fn loops(&self, image: &Path) -> usize {
        let (_, all) = output("losetup --list --noheadings --output BACK-FILE");
        let image = image.to_string_lossy();
        all.lines()
            .filter(|l| l.trim().starts_with(&*image))
            .count()
    }

    fn tap(&self, ip: &str) -> String {
        let octet = ip.rsplit('.').next().unwrap().parse().unwrap();
        slot_identity(octet).0
    }

    pub(super) fn uid(&self, ip: &str) -> Option<u32> {
        crate::vm_launch::mail_uid(&self.tap(ip)).ok()
    }

    pub(super) fn tap_owner(&self, ip: &str) -> Option<u32> {
        let path = format!("/sys/class/net/{}/owner", self.tap(ip));
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    /// Whether the whole fence stands, without anything having had to be put back.
    pub(super) fn fenced(&self, ip: &str) -> bool {
        if self.tap_owner(ip).is_none() {
            return false;
        }
        let rt = tokio::runtime::Runtime::new().unwrap();
        let repaired = rt.block_on(assert_mail_fence(&self.tap(ip)));
        matches!(repaired, Ok(false))
    }

    /// What is left of the mail VM under `mail/`, directories shared by all apart.
    pub(super) fn files_of_the_vm(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_name().to_string_lossy().starts_with("shop") {
                    found.push(e.path());
                } else if e.path().is_dir() {
                    walk(&e.path(), found);
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.data.join("mail"), &mut found);
        found
    }
}

/// Remove everything a run in `data` made. Goes on after a step that fails, and says so.
pub(super) fn clean(data: &Path) {
    assert!(
        data.join(OURS).exists(),
        "{data:?} is no run's of this test"
    );
    let quietly = |command: &str| {
        let (ok, said) = output(command);
        ok || {
            println!("cleaning: {command}: {}", said.trim());
            false
        }
    };
    // VMs first; the app VM of the probe is in no jail, but its command line names `data`.
    let _ = Command::new("pkill")
        .args(["-KILL", "-f"])
        .arg(format!("^{}/fc/firecracker", data.display()))
        .status();
    let parent = Path::new("/sys/fs/cgroup/jkbase-mail");
    let _ = std::fs::write(parent.join("cgroup.kill"), "1");
    std::thread::sleep(Duration::from_secs(1));
    for leaf in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        if leaf.path().is_dir() {
            let _ = std::fs::remove_dir(leaf.path());
        }
    }
    if parent.exists() && std::fs::remove_dir(parent).is_err() {
        println!("cleaning: {} stays", parent.display());
    }
    let (_, loops) = output("losetup --list --noheadings --output NAME,BACK-FILE");
    for line in loops.lines() {
        if let Some((dev, file)) = line.trim().split_once(char::is_whitespace)
            && Path::new(file.trim()).starts_with(data)
        {
            quietly(&format!("losetup -d {dev}"));
        }
    }
    for dev in TAPS.into_iter().chain(["jkbr0", "jkonbox0"]) {
        if Path::new("/sys/class/net").join(dev).exists() {
            quietly(&format!("ip link del {dev}"));
        }
    }
    if Path::new("/run/netns").join(NETNS).exists() {
        quietly(&format!("ip netns del {NETNS}"));
    }
    for rule in OPEN {
        while output(&format!("iptables -w -C {rule}")).0 {
            quietly(&format!("iptables -w -D {rule}"));
        }
    }
    // Every hook into a chain of jkbase's, then the chains: none was here before.
    for (hook, chain) in [("INPUT", "JKMAILFW"), ("FORWARD", "JKMAILFWD")] {
        while output(&format!("iptables -w -t mangle -C {hook} -j {chain}")).0 {
            quietly(&format!("iptables -w -t mangle -D {hook} -j {chain}"));
        }
        if output(&format!("iptables -w -t mangle -S {chain}")).0 {
            quietly(&format!("iptables -w -t mangle -F {chain}"));
            quietly(&format!("iptables -w -t mangle -X {chain}"));
        }
    }
    let guard = crate::tap::RUNTIME_SOURCE_GUARD_CHAIN;
    for (table, hooks, chain) in [
        ("nat", &["PREROUTING"][..], "JKMAIL_L2"),
        ("filter", &["INPUT", "FORWARD"][..], guard),
    ] {
        if output(&format!("ebtables -t {table} -L {chain}")).0 {
            for hook in hooks {
                quietly(&format!("ebtables -t {table} -D {hook} -j {chain}"));
            }
            quietly(&format!("ebtables -t {table} -F {chain}"));
            quietly(&format!("ebtables -t {table} -X {chain}"));
        }
    }
    let left: Vec<_> = rules()
        .lines()
        .filter(|l| l.contains("JK"))
        .map(String::from)
        .collect();
    if !left.is_empty() {
        println!("cleaning: rules left: {left:#?}");
    }
    if let Err(e) = std::fs::remove_dir_all(data) {
        println!("cleaning: {}: {e}", data.display());
    }
}

/// Run as init in the probe's guest. A port nobody listens on refuses at once if the packet got
/// there and its answer back; a fence is silence.
const PROBE: &str = r#"#!/bin/bash
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
for to in 172.16.0.1/587 172.16.0.1/22 172.16.0.1/80 172.16.0.1/443 172.16.0.1/4200 \
          10.99.77.1/80 10.99.77.2/80 10.99.77.2/587 10.99.77.2/25 169.254.169.254/80; do
  timeout 4 bash -c "exec 3<>/dev/tcp/$to" 2>/dev/null
  if [ $? = 124 ]; then echo "probe $to silence"; else echo "probe $to reached"; fi
done
for i in 1 2 3; do echo hello > /dev/udp/172.16.0.1/53; done
echo "probe done"
while :; do sleep 60; done
"#;

/// The real launcher and fence around a guest that tries every way out: as a mail VM, as an app VM
/// in the same slot (which shows that the probe can reach things), and as a mail VM again.
pub(super) fn what_the_guest_reaches(world: &World) {
    let data = &world.data;
    let (rootfs, script) = (data.join("probe.ext4"), data.join("probe.sh"));
    std::fs::copy(input("JKB_PROBE_ROOTFS"), &rootfs).unwrap();
    std::fs::set_permissions(&rootfs, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::write(&script, PROBE).unwrap();
    let write = format!("write {} /sbin/init", script.display());
    for command in ["rm /sbin/init", &write, "sif /sbin/init mode 0100755"] {
        let done = Command::new("debugfs")
            .args(["-w", "-R", command])
            .arg(&rootfs)
            .output()
            .unwrap();
        assert!(done.status.success(), "{command}");
    }
    let dns = UdpSocket::bind("172.16.0.1:53").unwrap();
    dns.set_nonblocking(true).unwrap();

    let store = Store::open(&data.join("probe.redb")).unwrap();
    let plat = platform(data, store);
    let launcher = Launcher::of(&plat);
    let (tap, ip, mac) = slot_identity(2);
    let config = VmConfig {
        firecracker_bin: plat.firecracker_bin.clone(),
        kernel_path: plat.kernel_path.clone(),
        rootfs_path: rootfs,
        metadata_image_path: None,
        layer_paths: vec![],
        data_disk_path: None,
        vcpu_count: 1,
        mem_size_mib: 256,
        tap_device: Some(tap.clone()),
        guest_mac: Some(mac),
        guest_ip: Some(ip),
        gateway_ip: Some("172.16.0.1".into()),
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    // As at a server's start; an app VM's guard hangs in it.
    rt.block_on(crate::tap::ensure_runtime_source_guard_chain())
        .unwrap();
    for (id, role) in [
        ("probe.mail", VmRole::Mail),
        ("probe", VmRole::App),
        ("probe.mail", VmRole::Mail),
    ] {
        let console = jkbase_common::vm_paths::run(data, id).join("console.log");
        let _ = std::fs::remove_file(&console);
        let said = rt.block_on(async {
            setup_tap(&tap, role).await.unwrap();
            let mut vm = launcher.start(id, &config).await.unwrap();
            let begun = Instant::now();
            let said = loop {
                let said = std::fs::read(&console).unwrap_or_default();
                let said = String::from_utf8_lossy(&said).into_owned();
                if said.contains("probe done") {
                    break said;
                }
                assert!(begun.elapsed() < Duration::from_secs(90), "{id}: {said}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            };
            let _ = vm.stop().await;
            launcher.reap(id).await.unwrap();
            said
        });
        let reached = |to: &str| said.contains(&format!("probe {to} reached"));
        let mut asked = 0;
        while dns.recv(&mut [0; 64]).is_ok() {
            asked += 1;
        }
        let others = [
            "172.16.0.1/22",
            "172.16.0.1/80",
            "172.16.0.1/443",
            "172.16.0.1/4200",
            "10.99.77.1/80",
            "10.99.77.2/80",
            "10.99.77.2/587",
            "10.99.77.2/25",
        ];
        assert!(reached("172.16.0.1/587"), "{id}: {said}");
        for to in others {
            assert_eq!(reached(to), id == "probe", "{id} to {to}: {said}");
        }
        match role {
            VmRole::Mail => {
                assert!(!reached("169.254.169.254/80"), "{said}");
                assert_eq!(asked, 0, "{id} asked a name server");
            }
            VmRole::App | VmRole::Db => assert!(asked > 0, "{id}: {said}"),
        }
        println!("{id}: reaches what it may and nothing else");
    }
    rt.block_on(crate::tap::teardown_mail_slot(&tap)).unwrap();
}

//! The machine for the pass: refused if it isn't free, made ready, and put back.

use super::input;
use crate::tap::{assert_mail_fence, slot_identity};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Says that a directory is a run's own, so that cleaning up after it is safe.
const OURS: &str = "made-by-the-mail-onbox-pass";
/// Where the slots mail VMs had are noted.
const NOTES: &str = "/run/jkbase-mail-slots";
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

pub(super) fn output(command: &str) -> (bool, String) {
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

pub(crate) fn run(command: &str) {
    let (ok, said) = output(command);
    assert!(ok, "{command}: {said}");
}

fn rules() -> String {
    [
        "iptables-save",
        "ip6tables-save",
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
pub(crate) fn in_the_way() -> Vec<String> {
    let mut found = Vec::new();
    // Empty is free: so a run in a mount namespace of its own can hide an old one it can't reach.
    let data = Path::new("/var/jkbase");
    if data.exists() && !std::fs::read_dir(data).is_ok_and(|mut d| d.next().is_none()) {
        found.push(data.display().to_string());
    }
    for path in [
        "/etc/systemd/system/jkbase.service",
        "/sys/fs/cgroup/jkbase-mail",
        "/sys/fs/cgroup/jkbase-runtime",
        "/sys/fs/cgroup/jkbase-build",
        "/sys/class/net/jkbr0",
        "/sys/class/net/jkbuild0",
        "/run/netns/jkonbox",
        NOTES,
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
    pub(super) data: PathBuf,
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
        world.take_layers(&input("JKB_BASELAYERS"));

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

    /// The layers in `store` are the ones for new VMs from now on. Those of before stay: a VM may
    /// have them.
    pub(super) fn take_layers(&self, store: &Path) {
        let ours = self.data.join("baselayers");
        std::fs::create_dir_all(&ours).unwrap();
        let manifest = std::fs::read_to_string(store.join("platform.json")).unwrap();
        for layer in std::fs::read_dir(store).unwrap().flatten() {
            let name = layer.file_name().into_string().unwrap();
            let to = ours.join(&name);
            if name != "platform.json" && manifest.contains(&name) && !to.exists() {
                std::fs::copy(layer.path(), &to).unwrap();
                std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o444)).unwrap();
            }
        }
        let new = ours.join("platform.json.new");
        std::fs::write(&new, manifest).unwrap();
        std::fs::rename(new, ours.join("platform.json")).unwrap();
    }

    /// Whether a rule of the mail fence names the slot of `ip`.
    pub(super) fn mail_rules(&self, ip: &str) -> bool {
        let (_, l3) = output("iptables-save -t mangle");
        let (_, l2) = output("ebtables -t nat -L");
        l3.contains(&format!("{ip}/32"))
            || l3.contains(&format!("-i {} ", self.tap(ip)))
            || l2.contains(&format!("-i {} ", self.tap(ip)))
    }

    pub(super) fn loops(&self, image: &Path) -> usize {
        loops_on(image).len()
    }

    fn tap(&self, ip: &str) -> String {
        let octet = ip.rsplit('.').next().unwrap().parse().unwrap();
        slot_identity(octet).0
    }

    pub(super) fn uid(&self, ip: &str) -> Option<u32> {
        crate::vm_launch::jail_uid(crate::vm_identity::VmRole::Mail, &self.tap(ip)).ok()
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

/// The loop devices on `image`, also once its name is gone.
pub(super) fn loops_on(image: &Path) -> Vec<String> {
    let (ok, all) = output("losetup --list --noheadings --output NAME,BACK-FILE");
    assert!(ok, "{all}");
    let on = all.lines().filter_map(|l| {
        let (dev, file) = l.trim().split_once(char::is_whitespace)?;
        let its = file.trim().starts_with(&*image.to_string_lossy());
        its.then(|| dev.to_string())
    });
    on.collect()
}

fn quietly(command: &str) -> bool {
    let (ok, said) = output(command);
    ok || {
        println!("cleaning: {command}: {}", said.trim());
        false
    }
}

/// Remove the chains of jkbase's and the hooks into them, on a machine that had none.
pub(crate) fn clean_rules() {
    // Every hook into a chain of jkbase's, then the chains.
    for (cmd, hook, chain) in [
        ("iptables", "INPUT", "JKMAILFW"),
        ("iptables", "FORWARD", "JKMAILFWD"),
        ("iptables", "OUTPUT", "JKJAILOUT"),
        ("ip6tables", "OUTPUT", "JKJAILOUT"),
    ] {
        let mangle = format!("{cmd} -w -t mangle");
        while output(&format!("{mangle} -C {hook} -j {chain}")).0 {
            quietly(&format!("{mangle} -D {hook} -j {chain}"));
        }
        if output(&format!("{mangle} -S {chain}")).0 {
            quietly(&format!("{mangle} -F {chain}"));
            quietly(&format!("{mangle} -X {chain}"));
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
    if Path::new(NOTES).exists()
        && let Err(e) = std::fs::remove_dir_all(NOTES)
    {
        println!("cleaning: {NOTES}: {e}");
    }
}

/// The devices of a copy cut short, which hold `loops`: those on none of them are somebody else's.
fn clean_copies(loops: &[&str]) {
    let Ok(names) = jkbase_substrate::disk_copy::Place::new("").devices() else {
        return println!("cleaning: the devices of copies can't be listed");
    };
    for name in names {
        // "1 dependencies  : (loop3)"
        let (_, on) = output(&format!("dmsetup deps -o devname {name}"));
        let is_on = |dev: &&str| on.contains(&format!("({})", dev.trim_start_matches("/dev/")));
        if loops.iter().any(is_on) {
            quietly(&format!("dmsetup remove --retry {name}"));
        }
    }
}

/// Remove everything a run in `data` made. Goes on after a step that fails, and says so.
pub(super) fn clean(data: &Path) {
    assert!(
        data.join(OURS).exists(),
        "{data:?} is no run's of this test"
    );
    // VMs first; one of the earlier kind by its command line, which names `data`.
    let _ = Command::new("pkill")
        .args(["-KILL", "-f"])
        .arg(format!("^{}/fc/firecracker", data.display()))
        .status();
    let parents = ["jkbase-mail", "jkbase-app", "jkbase-db"];
    let parents = parents.map(|p| Path::new("/sys/fs/cgroup").join(p));
    for parent in &parents {
        let _ = std::fs::write(parent.join("cgroup.kill"), "1");
    }
    std::thread::sleep(Duration::from_secs(1));
    for parent in &parents {
        for leaf in std::fs::read_dir(parent).into_iter().flatten().flatten() {
            if leaf.path().is_dir() {
                let _ = std::fs::remove_dir(leaf.path());
            }
        }
        if parent.exists() && std::fs::remove_dir(parent).is_err() {
            println!("cleaning: {} stays", parent.display());
        }
    }
    // The website's VM of `off.rs`.
    for cgroup in ["jkbase-runtime/shop", "jkbase-runtime"] {
        let _ = std::fs::remove_dir(Path::new("/sys/fs/cgroup").join(cgroup));
    }
    let (_, loops) = output("losetup --list --noheadings --output NAME,BACK-FILE");
    let loops = loops.lines().filter_map(|line| {
        let (dev, file) = line.trim().split_once(char::is_whitespace)?;
        Path::new(file.trim()).starts_with(data).then_some(dev)
    });
    let loops: Vec<_> = loops.collect();
    clean_copies(&loops);
    for dev in loops {
        quietly(&format!("losetup -d {dev}"));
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
    clean_rules();
    if let Err(e) = std::fs::remove_dir_all(data) {
        println!("cleaning: {}: {e}", data.display());
    }
}

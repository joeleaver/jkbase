//! A guest that tries every way out, with ordinary connections and with frames of its own making.
//!
//! Not tried: IPv6 by the guest's own stack (it boots without), and a TCP fragment to the host, which
//! the L2 layer lets pass and iptables sees only put together again.

use super::world::{World, run};
use super::{input, platform};
use crate::tap::{setup_tap, slot_identity};
use crate::vm_identity::VmRole;
use crate::vm_launch::Launcher;
use jkbase_control::store::Store;
use jkbase_orch::vm::VmConfig;
use std::collections::BTreeSet;
use std::net::UdpSocket;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::time::{Duration, Instant};

/// The frames the guest makes, and whether a mail VM's get to the bridge. An app VM's all do.
const FRAMES: [(&str, bool); 9] = [
    ("own", true),
    ("arp", true),
    ("address", false),
    ("mac", false),
    ("arp-address", false),
    ("arp-mac", false),
    ("vlan", false),
    ("ipv6", false),
    ("fragment", false),
];

/// Everything that comes up to a device, which for a bridge is what its L2 rules let pass.
struct Sniffer(OwnedFd);

impl Sniffer {
    fn on(device: &str) -> Self {
        let name = std::ffi::CString::new(device).unwrap();
        let every = (libc::ETH_P_ALL as u16).to_be();
        // SAFETY: plain calls; the address is zeroed, filled and passed with its own size, and the
        // descriptor is new and nobody else's.
        unsafe {
            let kind = libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
            let fd = libc::socket(libc::AF_PACKET, kind, i32::from(every));
            assert!(fd >= 0, "{}", std::io::Error::last_os_error());
            let fd = OwnedFd::from_raw_fd(fd);
            let mut at: libc::sockaddr_ll = std::mem::zeroed();
            at.sll_family = libc::AF_PACKET as u16;
            at.sll_protocol = every;
            at.sll_ifindex = libc::if_nametoindex(name.as_ptr()) as i32;
            let size = std::mem::size_of_val(&at) as u32;
            let bound = libc::bind(fd.as_raw_fd(), (&raw const at).cast(), size);
            assert_eq!(bound, 0, "{}", std::io::Error::last_os_error());
            Self(fd)
        }
    }

    /// The names of the probe's frames that came since the last call.
    fn seen(&self) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        let mut frame = [0u8; 2048];
        loop {
            // SAFETY: writes at most the buffer's size into it.
            let n = unsafe {
                libc::recv(
                    self.0.as_raw_fd(),
                    frame.as_mut_ptr().cast(),
                    frame.len(),
                    0,
                )
            };
            let Ok(n) = usize::try_from(n) else {
                return seen;
            };
            let text = String::from_utf8_lossy(&frame[..n]);
            if let Some((name, _)) = text
                .split_once("jkprobe-")
                .and_then(|(_, rest)| rest.split_once('.'))
            {
                seen.insert(name.to_string());
            }
        }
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
perl -e '
  my ($if) = `ip -o link show eth0` =~ /^(\d+):/;
  my ($me, $another, $all, $local) =
    map { pack "H12", $_ } qw(aafc00000002 aafc00000009 ffffffffffff 0180c200000e);
  my ($ip, $other, $host) = map { pack "C4", split /\./ } qw(172.16.0.2 172.16.0.9 172.16.0.1);
  socket(S, 17, 3, 0x0300) or print "probe error socket: $!\n";
  sub frame {
    my ($to, $from, $type, $data) = @_;
    my $where = pack "SniSCCa8", 17, $type, $if, 0, 0, 6, $to;
    for (1 .. 3) {
      send(S, $to . $from . pack("n", $type) . $data . "\0" x 20, 0, $where)
        or print "probe error send: $!\n";
    }
  }
  sub ip4 {
    my ($src, $proto, $offset, $data) = @_;
    my $head = pack "CCnnnCCna4a4", 0x45, 0, 20 + length $data, 1, $offset, 64, $proto, 0, $src, $host;
    my $sum = unpack "%32n*", $head;
    $sum = ($sum >> 16) + ($sum & 0xffff) for 1 .. 2;
    substr($head, 10, 2) = pack "n", ~$sum & 0xffff;
    $head . $data;
  }
  sub tcp { pack("nnNNnnnn", 40000, 587, 1, 0, 0x5002, 1024, 0, 0) . "jkprobe-$_[0]." }
  sub arp { pack("nnCCna6a4a6a4", 1, 0x800, 6, 4, 1, $_[0], $_[1], "\0" x 6, $host) . "jkprobe-$_[2]." }
  frame($all, $me, 0x800, ip4($ip, 6, 0, tcp("own")));
  frame($all, $me, 0x800, ip4($other, 6, 0, tcp("address")));
  frame($all, $another, 0x800, ip4($ip, 6, 0, tcp("mac")));
  frame($all, $me, 0x806, arp($me, $ip, "arp"));
  frame($all, $me, 0x806, arp($me, $other, "arp-address"));
  frame($all, $me, 0x806, arp($another, $ip, "arp-mac"));
  frame($all, $me, 0x8100, pack("nn", 5, 0x800) . ip4($ip, 6, 0, tcp("vlan")));
  frame($all, $me, 0x86dd, pack("NnCCa16a16", 0x60000000, 40, 59, 64, "", "") . tcp("ipv6"));
  frame($all, $me, 0x800, ip4($ip, 17, 100, tcp("fragment")));
  frame($local, $me, 0x800, ip4($ip, 17, 0, pack("nnnn", 40000, 53, 18, 0) . "link-local"));
'
sleep 1
echo "probe done"
while :; do sleep 60; done
"#;

/// The real launcher and fence around a guest that tries every way out: as a mail VM, as an app VM
/// in the same slot (which shows that the probe can reach things), and as a mail VM again.
///
/// Its source guard is flushed each time, so that what stops the mail VM is the mail fence alone.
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

    let bridge = Sniffer::on("jkbr0");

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
        let console = jkbase_common::vm_paths::run(data, id)
            .join(id)
            .join("console.log");
        let _ = std::fs::remove_file(&console);
        let said = rt.block_on(async {
            setup_tap(&tap, role, launcher.starts_as(role))
                .await
                .unwrap();
            run(&format!(
                "ebtables -t filter -F {}",
                crate::tap::RUNTIME_SOURCE_GUARD_CHAIN
            ));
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
        assert!(!said.contains("probe error"), "{id}: {said}");
        let (mut asked, mut link_local) = (0, 0);
        let mut packet = [0; 64];
        while let Ok(n) = dns.recv(&mut packet) {
            asked += 1;
            link_local += u32::from(packet[..n].starts_with(b"link-local"));
        }
        // An app VM's tells whether this host takes such a frame at all.
        println!("{id}: {link_local} link-local frames arrived");
        let seen = bridge.seen();
        for (frame, by_mail) in FRAMES {
            let expected = by_mail || id == "probe";
            assert_eq!(seen.contains(frame), expected, "{id}, {frame}: {seen:?}");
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

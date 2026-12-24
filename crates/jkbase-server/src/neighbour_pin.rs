//! Pinning a VM's entry in the host's neighbour (ARP) table: while pinned, what the host sends the
//! VM goes to the bridge whether or not its guest answers ARP. [`crate::own_db_traffic`] relies on
//! that. Never longer than needed: to a VM that is gone, a pinned entry sends into the void, where
//! an ordinary one soon tells the sender that nobody is there.

use anyhow::Context;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;

const BRIDGE: &str = "jkbr0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Neighbour {
    pub(crate) ip: Ipv4Addr,
    mac: [u8; 6],
}

impl Neighbour {
    pub(crate) fn new(ip: &str, mac: &str) -> anyhow::Result<Self> {
        let bytes: Result<Vec<u8>, _> = mac
            .split(':')
            .map(|byte| u8::from_str_radix(byte, 16))
            .collect();
        Ok(Self {
            ip: ip.parse().context("a VM's address")?,
            mac: bytes
                .ok()
                .and_then(|b| b.try_into().ok())
                .context("a VM's MAC")?,
        })
    }
}

/// Pin `vm`'s entry, or make it an ordinary one again: usable, and checked at its next use.
pub(crate) fn set_pinned(vm: &Neighbour, pinned: bool) -> io::Result<()> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let req = request(vm, pinned);
    // SAFETY: SIOCSARP reads one `arpreq`.
    match unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCSARP, &req) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

fn request(vm: &Neighbour, pinned: bool) -> libc::arpreq {
    // SAFETY: all zeroes is a valid `arpreq`, plain data.
    let mut req: libc::arpreq = unsafe { std::mem::zeroed() };
    req.arp_pa.sa_family = libc::AF_INET as libc::sa_family_t;
    // The address of a `sockaddr_in` follows its port.
    for (to, byte) in req.arp_pa.sa_data[2..6].iter_mut().zip(vm.ip.octets()) {
        *to = byte as libc::c_char;
    }
    req.arp_ha.sa_family = libc::ARPHRD_ETHER;
    for (to, byte) in req.arp_ha.sa_data.iter_mut().zip(vm.mac) {
        *to = byte as libc::c_char;
    }
    req.arp_flags = libc::ATF_COM | if pinned { libc::ATF_PERM } else { 0 };
    for (to, byte) in req.arp_dev.iter_mut().zip(BRIDGE.bytes()) {
        *to = byte as libc::c_char;
    }
    req
}

/// Unpin what an earlier server process left pinned.
pub(crate) fn unpin_all() {
    let table = std::fs::read_to_string("/proc/net/arp").unwrap_or_default();
    for vm in pinned(&table) {
        if let Err(e) = set_pinned(&vm, false) {
            tracing::warn!(ip = %vm.ip, error = %e, "could not unpin a VM's neighbour entry");
        }
    }
}

/// The bridge's pinned entries in `table`, `/proc/net/arp`'s text.
fn pinned(table: &str) -> Vec<Neighbour> {
    let entry = |line: &str| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [ip, _type, flags, mac, _mask, dev] = fields[..] else {
            return None;
        };
        let flags = libc::c_int::from_str_radix(flags.strip_prefix("0x")?, 16).ok()?;
        (dev == BRIDGE && flags & libc::ATF_PERM != 0).then(|| Neighbour::new(ip, mac).ok())?
    };
    table.lines().filter_map(entry).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_bridges_pinned_entries() {
        let table = "\
IP address       HW type     Flags       HW address            Mask     Device
172.16.0.2       0x1         0x6         aa:fc:00:00:00:02     *        jkbr0
172.16.0.3       0x1         0x2         aa:fc:00:00:00:03     *        jkbr0
10.0.0.9         0x1         0x6         aa:fc:00:00:00:09     *        eth0
";
        let vm = Neighbour::new("172.16.0.2", "AA:FC:00:00:00:02").unwrap();
        assert_eq!(pinned(table), [vm]);
    }

    /// `struct arpreq` as arp(7) has it.
    #[test]
    fn the_request_is_the_kernels() {
        let vm = Neighbour::new("172.16.0.2", "AA:FC:00:00:00:02").unwrap();
        for (pinned, flags) in [(true, 6), (false, 2)] {
            let req = request(&vm, pinned);
            // SAFETY: plain data, initialised whole, with no padding.
            let bytes: [u8; 68] = unsafe { std::mem::transmute(req) };
            let mut want = vec![2, 0, 0, 0, 172, 16, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0];
            want.extend([1, 0, 0xaa, 0xfc, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]);
            want.extend([flags, 0, 0, 0]);
            want.extend([0; 16]);
            want.extend(b"jkbr0\0\0\0\0\0\0\0\0\0\0\0");
            assert_eq!(bytes[..], want[..]);
        }
    }

    #[test]
    fn a_malformed_identity_is_refused() {
        assert!(Neighbour::new("172.16.0.2", "aa:fc:00:00:00").is_err());
        assert!(Neighbour::new("172.16.0.2", "").is_err());
        assert!(Neighbour::new("nowhere", "aa:fc:00:00:00:02").is_err());
    }
}

//! What a dedicated project's app and its own database say to each other is free. The gateway
//! ([`crate::db_gateway`]) relays it, so it crosses the TAP of both VMs and is in both usage rows'
//! counters: this ledger tells the meter how much of each TAP's bytes that was.
//!
//! Both guests are assumed to cheat, and a credit too many would hide outside traffic. So nothing
//! is taken from what the relay read or wrote, only from what the host's kernel says of the
//! gateway's own sockets: bytes received, which came through the TAP, and bytes the guest acknowledged
//! (one that is merely written may wait in the host for ever).
//!
//! A guest can acknowledge what never reached it, so nothing sent to it may get lost without being
//! seen: its neighbour entry is pinned while its connections are counted (it can't have the host hold
//! packets back by not answering ARP), its MAC is pinned to its bridge port
//! ([`crate::tap::pin_to_port`]: no other guest can draw them away), and what the TAP itself drops
//! is debited by [`crate::metering::SamplerState`].
//! Payload only: packet headers and retransmissions stay counted.

use crate::neighbour_pin::{self, Neighbour};
use std::collections::HashMap;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex, MutexGuard};

/// One TAP device's time as one VM's: the usage row, and the device's index. A device made anew
/// under the same name has another index, so no credit outlives the counters it is taken from.
pub(crate) type Tap = (String, u32);

/// Bytes between a VM and the gateway, seen from the host like a TAP's: `rx` came from the guest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OwnDbBytes {
    pub(crate) rx: u64,
    pub(crate) tx: u64,
    /// Written for the guest, and not acknowledged yet.
    pub(crate) unacked: u64,
}

impl OwnDbBytes {
    /// `later` follows `self`: what moved adds up, what waits is what waits now.
    pub(crate) fn then(self, later: Self) -> Self {
        Self {
            rx: self.rx.saturating_add(later.rx),
            tx: self.tx.saturating_add(later.tx),
            unacked: later.unacked,
        }
    }
}

/// A VM at the other end of a counted connection.
#[derive(Clone, Debug)]
pub(crate) struct CountedVm {
    pub(crate) tap: Tap,
    pub(crate) neighbour: Neighbour,
}

type SetPinned = Box<dyn Fn(&Neighbour, bool) -> io::Result<()> + Send + Sync>;

pub(crate) struct OwnDbTraffic {
    ledger: Mutex<Ledger>,
    /// [`neighbour_pin::set_pinned`]; tests have no bridge.
    set_pinned: SetPinned,
}

impl Default for OwnDbTraffic {
    fn default() -> Self {
        Self {
            ledger: Mutex::default(),
            set_pinned: Box::new(neighbour_pin::set_pinned),
        }
    }
}

#[derive(Default)]
struct Ledger {
    next: u64,
    open: HashMap<u64, Leg>,
    /// Of closed connections, since the last [`OwnDbTraffic::take`].
    closed: HashMap<Tap, OwnDbBytes>,
    /// How many open connections need each VM's neighbour entry pinned.
    pins: HashMap<Ipv4Addr, usize>,
}

/// One gateway socket: a connection's leg to the app VM, or to the database's.
struct Leg {
    vm: CountedVm,
    socket: OwnedFd,
    /// The socket's totals already handed out.
    taken: (u64, u64),
}

impl Leg {
    /// What moved since the last call.
    fn moved(&mut self) -> OwnDbBytes {
        let Some((rx, tx)) = tcp_totals(&self.socket) else {
            return OwnDbBytes::default();
        };
        let (rx0, tx0) = std::mem::replace(&mut self.taken, (rx, tx));
        OwnDbBytes {
            rx: rx.saturating_sub(rx0),
            tx: tx.saturating_sub(tx0),
            unacked: unacked(&self.socket),
        }
    }
}

impl OwnDbTraffic {
    /// Count `socket`, a connection to `vm`, until the returned guard is dropped. The guard holds
    /// the socket open too: drop it as soon as the relay ends. `None` (its bytes are charged like
    /// any other) if the socket can't be held, or the VM's neighbour entry not be pinned.
    pub(crate) fn count(self: &Arc<Self>, vm: CountedVm, socket: &impl AsFd) -> Option<CountedLeg> {
        let socket = socket.as_fd().try_clone_to_owned().ok()?;
        let mut ledger = self.ledger();
        let ip = vm.neighbour.ip;
        if !ledger.pins.contains_key(&ip)
            && let Err(e) = (self.set_pinned)(&vm.neighbour, true)
        {
            tracing::warn!(vm = %vm.tap.0, error = %e, "own-database traffic is charged: neighbour entry not pinned");
            return None;
        }
        *ledger.pins.entry(ip).or_default() += 1;
        let id = ledger.next;
        ledger.next += 1;
        let taken = (0, 0);
        ledger.open.insert(id, Leg { vm, socket, taken });
        Some(CountedLeg {
            traffic: self.clone(),
            id,
        })
    }

    /// What moved since the last call, per TAP. Call it before reading the TAPs' counters: they
    /// then hold every byte in here.
    pub(crate) fn take(&self) -> HashMap<Tap, OwnDbBytes> {
        let mut ledger = self.ledger();
        let mut moved = std::mem::take(&mut ledger.closed);
        for leg in ledger.open.values_mut() {
            add(&mut moved, &leg.vm.tap.clone(), leg.moved());
        }
        moved
    }

    /// One connection less needs `vm` pinned.
    fn unpin(&self, ledger: &mut Ledger, vm: &Neighbour) {
        let left = ledger.pins.remove(&vm.ip).unwrap_or(1) - 1;
        if left > 0 {
            ledger.pins.insert(vm.ip, left);
        } else if let Err(e) = (self.set_pinned)(vm, false) {
            tracing::warn!(ip = %vm.ip, error = %e, "could not unpin a VM's neighbour entry");
        }
    }

    /// With `set_pinned` in place of the host's neighbour table.
    #[cfg(test)]
    pub(crate) fn for_test(
        set_pinned: impl Fn(&Neighbour, bool) -> io::Result<()> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            set_pinned: Box::new(set_pinned),
            ..Self::default()
        })
    }

    /// As if a connection had moved `bytes` and ended.
    #[cfg(test)]
    pub(crate) fn moved(&self, tap: Tap, bytes: OwnDbBytes) {
        add(&mut self.ledger().closed, &tap, bytes);
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Add one connection's bytes to its TAP's.
fn add(to: &mut HashMap<Tap, OwnDbBytes>, tap: &Tap, more: OwnDbBytes) {
    let sum = to.entry(tap.clone()).or_default();
    let unacked = sum.unacked.saturating_add(more.unacked);
    *sum = OwnDbBytes {
        unacked,
        ..sum.then(more)
    };
}

pub(crate) struct CountedLeg {
    traffic: Arc<OwnDbTraffic>,
    id: u64,
}

impl Drop for CountedLeg {
    fn drop(&mut self) {
        let mut ledger = self.traffic.ledger();
        if let Some(mut leg) = ledger.open.remove(&self.id) {
            let last = OwnDbBytes {
                unacked: 0, // never credited from here on
                ..leg.moved()
            };
            add(&mut ledger.closed, &leg.vm.tap, last);
            self.traffic.unpin(&mut ledger, &leg.vm.neighbour);
        }
    }
}

/// The index of the network device `name`.
pub(crate) fn ifindex(name: &str) -> Option<u32> {
    let index = std::fs::read_to_string(format!("/sys/class/net/{name}/ifindex")).ok()?;
    index.trim().parse().ok()
}

/// `(received, acknowledged by the peer)` over a TCP connection's life, payload bytes.
fn tcp_totals(socket: &OwnedFd) -> Option<(u64, u64)> {
    // `struct tcp_info` of linux/tcp.h, whose layout only ever grows; `libc`'s stops before these.
    const BYTES_ACKED: usize = 120;
    const BYTES_RECEIVED: usize = 128;
    let mut info = [0u8; BYTES_RECEIVED + 8];
    let mut len = info.len() as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes into `info`, which is that long.
    let got = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            info.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if got != 0 || (len as usize) < info.len() {
        return None;
    }
    let field = |at: usize| Some(u64::from_ne_bytes(info[at..at + 8].try_into().ok()?));
    Some((field(BYTES_RECEIVED)?, field(BYTES_ACKED)?))
}

/// Bytes written to the socket that the peer has not acknowledged.
fn unacked(socket: &OwnedFd) -> u64 {
    let mut queued: libc::c_int = 0;
    // SAFETY: SIOCOUTQ (= TIOCOUTQ) writes one int.
    let got = unsafe { libc::ioctl(socket.as_raw_fd(), libc::TIOCOUTQ, &mut queued) };
    if got == 0 {
        u64::try_from(queued).unwrap_or(0)
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn tap(row: &str) -> Tap {
        (row.to_string(), 7)
    }

    fn vm(row: &str) -> CountedVm {
        CountedVm {
            tap: tap(row),
            neighbour: Neighbour::new("172.16.0.9", "AA:FC:00:00:00:09").unwrap(),
        }
    }

    /// The neighbour entry is pinned before a VM's first connection counts, until its last has
    /// ended; if it can't be, nothing counts.
    #[tokio::test]
    async fn a_vm_is_pinned_while_its_connections_count() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let traffic = OwnDbTraffic::for_test(move |_, pinned| {
            seen.lock().unwrap().push(pinned);
            Ok(())
        });
        let (host, _guest) = pair().await;
        let first = traffic.count(vm("p"), &host).unwrap();
        let second = traffic.count(vm("p"), &host).unwrap();
        drop(first);
        assert_eq!(*calls.lock().unwrap(), [true]);
        drop(second);
        assert_eq!(*calls.lock().unwrap(), [true, false]);
        let _third = traffic.count(vm("p"), &host).unwrap();
        assert_eq!(*calls.lock().unwrap(), [true, false, true]);

        let refused = OwnDbTraffic::for_test(|_, _| Err(io::ErrorKind::PermissionDenied.into()));
        assert!(refused.count(vm("p"), &host).is_none());
        assert!(refused.take().is_empty());
    }

    async fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let guest = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        (l.accept().await.unwrap().0, guest)
    }

    /// Every byte is handed out once, in its own direction, whether the connection is open or has
    /// ended in the meantime.
    #[tokio::test]
    async fn bytes_are_handed_out_once() {
        let traffic = OwnDbTraffic::for_test(|_, _| Ok(()));
        let (mut host, mut guest) = pair().await;
        let leg = traffic.count(vm("p"), &host).unwrap();
        guest.write_all(&[1; 5000]).await.unwrap();
        host.read_exact(&mut [0; 5000]).await.unwrap();
        host.write_all(&[2; 300]).await.unwrap();
        guest.read_exact(&mut [0; 300]).await.unwrap();
        let first = traffic.take()[&tap("p")];
        assert_eq!(first.rx, 5000);
        // The kernel counts the handshake as one byte.
        assert!((300..=301).contains(&first.tx), "{first:?}");
        assert_eq!(traffic.take()[&tap("p")], OwnDbBytes::default());

        guest.write_all(&[1; 70]).await.unwrap();
        host.read_exact(&mut [0; 70]).await.unwrap();
        drop(leg);
        assert_eq!(traffic.take()[&tap("p")].rx, 70);
        assert!(traffic.take().is_empty(), "a closed connection is gone");
    }

    /// A guest that stops reading: what the host wrote and holds is no traffic of its VM's.
    #[tokio::test]
    async fn bytes_the_guest_never_took_are_not_counted() {
        let traffic = OwnDbTraffic::for_test(|_, _| Ok(()));
        let (host, guest) = pair().await;
        let _leg = traffic.count(vm("p"), &host).unwrap();
        let mut written = 0;
        let mut full = 0;
        while full < 20 {
            match host.try_write(&[0; 65536]) {
                Ok(n) => (written, full) = (written + n as u64, 0),
                Err(_) => {
                    full += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
        }
        let moved = traffic.take()[&tap("p")];
        assert!(moved.unacked > 0);
        assert!(
            moved.tx + moved.unacked <= written + 1,
            "{moved:?} {written}"
        );
        drop(guest);
    }

    #[test]
    fn a_devices_index() {
        assert_eq!(ifindex("lo"), Some(1));
        assert_eq!(ifindex("jk-no-such"), None);
    }
}

//! What a dedicated project's app and its own database say to each other is free. The gateway
//! ([`crate::db_gateway`]) relays it, so it crosses the TAP of both VMs and is in both usage rows'
//! counters: this ledger tells the meter how much of each TAP's bytes that was.
//!
//! Both guests are assumed to cheat, and a credit too many would hide outside traffic. So nothing
//! is taken from what the relay read or wrote, only from what the host's kernel says of the
//! gateway's own sockets: a byte it received came through the TAP, and a byte the guest acknowledged
//! went through it (one that is merely written may wait in the host for ever). The one lie left, to
//! acknowledge a packet the TAP dropped, is covered by [`crate::metering::SamplerState`].
//! Payload only: packet headers and retransmissions stay counted.

use std::collections::HashMap;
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

#[derive(Default)]
pub(crate) struct OwnDbTraffic(Mutex<Ledger>);

#[derive(Default)]
struct Ledger {
    next: u64,
    open: HashMap<u64, Leg>,
    /// Of closed connections, since the last [`OwnDbTraffic::take`].
    closed: HashMap<Tap, OwnDbBytes>,
}

/// One gateway socket: a connection's leg to the app VM, or to the database's.
struct Leg {
    tap: Tap,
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
    /// Count `socket`, a connection to the VM behind `tap`, until the returned guard is dropped.
    /// The guard holds the socket open too: drop it as soon as the relay ends. `None` (its bytes
    /// are charged like any other) if the socket can't be held.
    pub(crate) fn count(self: &Arc<Self>, tap: Tap, socket: &impl AsFd) -> Option<CountedLeg> {
        let socket = socket.as_fd().try_clone_to_owned().ok()?;
        let mut ledger = self.ledger();
        let id = ledger.next;
        ledger.next += 1;
        let taken = (0, 0);
        ledger.open.insert(id, Leg { tap, socket, taken });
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
            add(&mut moved, &leg.tap.clone(), leg.moved());
        }
        moved
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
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
            add(&mut ledger.closed, &leg.tap, last);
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

    async fn pair() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let guest = TcpStream::connect(l.local_addr().unwrap()).await.unwrap();
        (l.accept().await.unwrap().0, guest)
    }

    /// Every byte is handed out once, in its own direction, whether the connection is open or has
    /// ended in the meantime.
    #[tokio::test]
    async fn bytes_are_handed_out_once() {
        let traffic = Arc::new(OwnDbTraffic::default());
        let (mut host, mut guest) = pair().await;
        let leg = traffic.count(tap("p"), &host).unwrap();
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
        let traffic = Arc::new(OwnDbTraffic::default());
        let (host, guest) = pair().await;
        let _leg = traffic.count(tap("p"), &host).unwrap();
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

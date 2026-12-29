//! What one question cost on the VM's TAP, from the kernel's own counts of its connection.

use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, BorrowedFd};

/// Ethernet, IPv4 and TCP, as the TAP counts them.
const HEADERS: u64 = 14 + 20 + 20;
/// In each segment, if both sides have them on.
const TIMESTAMPS: u64 = 12;
/// What a SYN has more than that: segment size, window scale and permission for SACK.
const SYN_MORE: u64 = 8;

const HAS_TIMESTAMPS: u8 = 1;
const ESTABLISHED: u8 = 1;
const CLOSE_WAIT: u8 = 8;

/// The kernel's `struct tcp_info` as far as it is wanted; libc's ends before the counts. The kernel only
/// ever adds to its end, and an old one leaves zeros.
#[repr(C)]
#[derive(Clone, Copy)]
struct TcpInfo {
    state: u8,
    _a: [u8; 4],
    options: u8,
    _b: [u8; 2],
    _c: [u32; 24],
    _d: [u64; 3],
    bytes_received: u64,
    segs_out: u32,
    segs_in: u32,
    _e: [u32; 4],
    _f: [u64; 4],
    _g: [u32; 2],
    bytes_sent: u64,
}

/// `(rx, tx)` as the VM's TAP has them, up to now and with the end that closing `socket` brings. An
/// estimate, seldom more than crosses it, as with frames that a guest doesn't take: the last frames of a
/// close, whose number is the guest's to choose, count as one each way, and ARP isn't counted.
pub(super) fn of(socket: BorrowedFd<'_>) -> (u64, u64) {
    info(socket).map_or((0, 0), |i| cost(&i))
}

fn info(socket: BorrowedFd<'_>) -> Option<TcpInfo> {
    // SAFETY: `TcpInfo` is plain numbers, for which zeros are a value; the kernel writes at most `len`
    // bytes into it.
    unsafe {
        let mut info: TcpInfo = zeroed();
        let mut len = size_of::<TcpInfo>() as libc::socklen_t;
        let done = libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            (&raw mut info).cast(),
            &mut len,
        );
        (done == 0).then_some(info)
    }
}

fn cost(i: &TcpInfo) -> (u64, u64) {
    // Nothing came back: the SYNs may never have left the host, as without an answer to its ARP.
    if i.segs_in == 0 {
        return (0, 0);
    }
    let (header, syn) = match i.options & HAS_TIMESTAMPS {
        0 => (HEADERS, 0),
        _ => (HEADERS + TIMESTAMPS, SYN_MORE),
    };
    let end = u64::from(matches!(i.state, ESTABLISHED | CLOSE_WAIT));
    let way = |bytes: u64, segs: u32| bytes + syn + header * (u64::from(segs) + end);
    (
        way(i.bytes_received, i.segs_in),
        way(i.bytes_sent, i.segs_out),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    /// Where `linux/tcp.h` has them.
    #[test]
    fn the_counts_are_where_the_kernel_puts_them() {
        assert_eq!(offset_of!(TcpInfo, options), 5);
        assert_eq!(offset_of!(TcpInfo, bytes_received), 128);
        assert_eq!(offset_of!(TcpInfo, segs_out), 136);
        assert_eq!(offset_of!(TcpInfo, bytes_sent), 200);
    }

    #[test]
    fn frames_count_with_their_headers() {
        // SAFETY: plain numbers.
        let none: TcpInfo = unsafe { zeroed() };
        let i = TcpInfo {
            state: ESTABLISHED,
            options: HAS_TIMESTAMPS,
            bytes_received: 500,
            bytes_sent: 150,
            segs_in: 3,
            segs_out: 4,
            ..none
        };
        assert_eq!(cost(&i), (500 + 8 + 66 * 4, 150 + 8 + 66 * 5));
        // Refused: a SYN and a reset.
        let refused = TcpInfo {
            segs_in: 1,
            segs_out: 1,
            ..none
        };
        assert_eq!(cost(&refused), (54, 54));
        let unheard = TcpInfo {
            segs_out: 2,
            ..none
        };
        assert_eq!(cost(&unheard), (0, 0));
    }
}

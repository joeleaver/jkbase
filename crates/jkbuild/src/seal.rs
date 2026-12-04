//! The fetch-phase network window, as the guest sees it: when the host will seal it, how
//! fetch reports it is done, and how the guest confirms the seal before anything runs
//! offline (lifecycle step 3, fetch → seal → compile).

use crate::buildpack::FetchWindow;
use crate::lifecycle::parse_cmdline_value;
use anyhow::{Result, bail};
use jkbuild_types::dockerfile::FETCH_DEADLINE_CMDLINE_KEY;
use jkbuild_types::{CACHE_SYNCED_MARKER, FETCH_COMPLETE_MARKER};
use std::io::Write;
use std::net::TcpStream;
use std::time::{Duration, Instant};

const CACHE: &str = crate::cache_drive::CACHE_MOUNTPOINT;

/// The longest window the guest accepts from the host (a day; the host's is 600 s). Bounds
/// the deadline arithmetic; a value past it is a garbled cmdline.
const MAX_WINDOW_SECS: u64 = 86_400;

/// The network window the host passed (`jkbase.fetch_deadline=<secs>`), or `None` if it
/// passed none. A value that isn't a whole number of seconds in `1..=`[`MAX_WINDOW_SECS`]
/// fails the build: a build told its window wrongly must not guess one.
pub(crate) fn fetch_window(cmdline: &str) -> Result<Option<FetchWindow>> {
    let Some(raw) = parse_cmdline_value(cmdline, FETCH_DEADLINE_CMDLINE_KEY) else {
        return Ok(None);
    };
    let secs = parse_window_secs(&raw)?;
    Ok(Some(window_from(secs, since_boot(), Instant::now())))
}

/// `raw` as window seconds. Pure.
fn parse_window_secs(raw: &str) -> Result<u64> {
    match raw.parse::<u64>() {
        Ok(secs)
            if raw.bytes().all(|b| b.is_ascii_digit()) && (1..=MAX_WINDOW_SECS).contains(&secs) =>
        {
            Ok(secs)
        }
        _ => bail!("{FETCH_DEADLINE_CMDLINE_KEY}={raw:?} is not a network window in seconds"),
    }
}

/// The window's end, measured from this VM's boot. The host's clock started before the VM
/// booted (it starts the VM, then the kernel boots), so this end falls a little AFTER the
/// host's seal, never before: the guest can't cut its own window short. Pure.
fn window_from(secs: u64, since_boot: Duration, now: Instant) -> FetchWindow {
    FetchWindow {
        ends: now + Duration::from_secs(secs).saturating_sub(since_boot),
        secs,
    }
}

/// Time since this VM booted (`CLOCK_BOOTTIME`), or zero if it can't be read (the end then
/// falls later still).
fn since_boot() -> Duration {
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: plain syscall writing into `ts`.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } != 0 {
        return Duration::ZERO;
    }
    Duration::new(
        ts.tv_sec.max(0) as u64,
        ts.tv_nsec.clamp(0, 999_999_999) as u32,
    )
}

/// Report fetch-complete and block until the host has sealed the network. `Err` — the
/// build fails WITHOUT compiling — if the seal isn't confirmed within [`SEAL_WAIT_MAX`].
/// `keep_cache` false (the buildpack forfeited the cache drive) reports it unsynced, so the
/// host keeps none of it.
pub(crate) fn seal_network(proxy: Option<&str>, keep_cache: bool) -> Result<()> {
    signal_fetch_complete(keep_cache);
    wait_for_seal(proxy)
}

/// Flush fetch's writes to the cache drive, report it, then report fetch-complete. The
/// host may copy the cache drive at the seal (with this VM paused) and keep only that
/// copy, and the cache ext4 has no journal, so the copy must not catch it mid-writeback:
/// flush first, and only then print the synced marker the host requires before it
/// copies. The order of the lines matters. No synced marker (a failed flush, no cache
/// drive, a forfeited cache) → nothing persists.
fn signal_fetch_complete(keep_cache: bool) {
    if keep_cache && sync_cache_drive() {
        println!("{CACHE_SYNCED_MARKER}");
    }
    println!("{FETCH_COMPLETE_MARKER}");
    let _ = std::io::stdout().flush();
}

/// `syncfs(2)` the cache drive — the host's copy needs nothing else flushed. `false`
/// unless `/cache` really is that drive: if it failed to mount (a corrupt image), the
/// tmpfs fallback would "sync" fine and the host would re-capture the broken image on
/// every build instead of dropping it.
fn sync_cache_drive() -> bool {
    use std::os::fd::AsRawFd;
    if !crate::cache_drive::cache_drive_mounted() {
        return false;
    }
    let Ok(dir) = std::fs::File::open(CACHE) else {
        return false;
    };
    unsafe { libc::syncfs(dir.as_raw_fd()) == 0 }
}

/// Consecutive unreachable probes that confirm the seal. One is not enough: a single
/// dropped connect to a live proxy would start COMPILE online.
const SEAL_CONFIRM_PROBES: u32 = 3;

/// Longest the guest waits for the seal. A healthy host seals within seconds of
/// fetch-complete (plus a bounded cache copy while this VM is paused); past this the
/// host is gone — e.g. restarted mid-build, orphaning this VM — so fail the build and
/// power off rather than wait forever or compile with the network possibly up.
const SEAL_WAIT_MAX: Duration = Duration::from_secs(300);

/// Block until the host has sealed the network (the proxy unreachable on
/// [`SEAL_CONFIRM_PROBES`] consecutive TCP probes). Fails CLOSED: COMPILE runs dependency
/// code that must never have the network (design §9 P2-7), so a seal that isn't
/// confirmed within [`SEAL_WAIT_MAX`] is an error, never "compile anyway". The host owns
/// the TAP; we cannot bring it back.
fn wait_for_seal(proxy: Option<&str>) -> Result<()> {
    let Some(proxy) = proxy else { return Ok(()) };
    let (host, port) = split_proxy(proxy);
    let authority = format!("{host}:{port}");
    let started = std::time::Instant::now();
    let mut unreachable = 0;
    while unreachable < SEAL_CONFIRM_PROBES {
        if started.elapsed() > SEAL_WAIT_MAX {
            anyhow::bail!(
                "the build network was not sealed within {}s; refusing to compile",
                SEAL_WAIT_MAX.as_secs()
            );
        }
        let reachable = std::net::ToSocketAddrs::to_socket_addrs(&authority)
            .ok()
            .and_then(|mut addrs| addrs.next())
            .map(|sa| TcpStream::connect_timeout(&sa, Duration::from_millis(500)).is_ok())
            .unwrap_or(false);
        unreachable = if reachable { 0 } else { unreachable + 1 };
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

fn split_proxy(proxy: &str) -> (String, String) {
    let no_scheme = proxy.split("://").last().unwrap_or(proxy);
    let authority = no_scheme.split('/').next().unwrap_or(no_scheme);
    match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.to_string()),
        None => (authority.to_string(), "80".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_whole_seconds_within_bounds() {
        assert_eq!(parse_window_secs("600").unwrap(), 600);
        assert_eq!(parse_window_secs("1").unwrap(), 1);
        for bad in [
            "0",
            "-5",
            "+600",
            "600s",
            "6e2",
            "86401",
            "99999999999999999999",
            "",
        ] {
            assert!(parse_window_secs(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_window_ends_its_length_after_boot() {
        let now = Instant::now();
        let w = window_from(600, Duration::from_secs(12), now);
        assert_eq!(w.secs, 600);
        assert_eq!(w.ends, now + Duration::from_secs(588));
        // Booted longer ago than the window: it has already ended.
        assert_eq!(window_from(10, Duration::from_secs(30), now).ends, now);
    }

    #[test]
    fn no_window_on_the_cmdline_is_none_and_a_bad_one_is_an_error() {
        assert_eq!(fetch_window("jkbase.proxy=x").unwrap(), None);
        let w = fetch_window("a jkbase.fetch_deadline=600 b")
            .unwrap()
            .unwrap();
        assert_eq!(w.secs, 600);
        assert!(w.ends <= Instant::now() + Duration::from_secs(600));
        assert!(fetch_window("jkbase.fetch_deadline=soon").is_err());
    }

    #[test]
    fn split_proxy_handles_scheme_and_default_port() {
        assert_eq!(
            split_proxy("http://10.0.0.1:3128"),
            ("10.0.0.1".to_string(), "3128".to_string())
        );
        assert_eq!(
            split_proxy("10.0.0.1"),
            ("10.0.0.1".to_string(), "80".to_string())
        );
    }
}

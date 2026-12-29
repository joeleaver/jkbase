//! What the host records about a VM whose agent stopped answering, before restarting it.
//!
//! The restart wipes the guest, so this is the only evidence left afterwards. Host-side only
//! (threat model): the Firecracker process's thread states and the VM's cgroup counters tell a
//! spinning guest from an idle (blocked) one; the host's own sockets to the guest tell an
//! unanswered SYN (full accept backlog) from a silent established connection. Nothing in the
//! guest's filesystem is mounted or parsed. The console tail is copied as opaque bytes — it is
//! guest-written, so it is stored for an operator to read and never interpreted here.

use std::fmt::Write as _;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How much of the end of `console.log` a report keeps.
pub(crate) const CONSOLE_TAIL: u64 = 64 * 1024;
/// Reports kept per project; older ones are deleted.
pub(crate) const KEEP_REPORTS: usize = 10;
/// The gap between the two cgroup CPU samples.
const CPU_SAMPLE: Duration = Duration::from_secs(1);

/// Everything the report is built from, gathered by the caller under the platform lock.
pub(crate) struct Subject<'a> {
    pub id: &'a str,
    pub ip: &'a str,
    pub fc_pid: Option<u32>,
    pub cgroup: PathBuf,
    pub console_log: PathBuf,
    pub probes: &'a [String],
}

/// Gather the report for `s` and write it under `dir/<id>/`, returning the file's path and a
/// one-line summary for the journal.
pub(crate) async fn record(dir: &Path, s: &Subject<'_>) -> std::io::Result<(PathBuf, String)> {
    let cpu_before = cpu_usage_usec(&s.cgroup);
    tokio::time::sleep(CPU_SAMPLE).await;
    let cpu_after = cpu_usage_usec(&s.cgroup);
    let cpu_pct = match (cpu_before, cpu_after) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a) as f64 / CPU_SAMPLE.as_micros() as f64 * 100.0),
        _ => None,
    };
    let ip: Option<Ipv4Addr> = s.ip.parse().ok();
    let sockets = ip.map(|ip| host_sockets_to(ip, 80)).unwrap_or_default();

    let mut summary = format!("probes: {}", s.probes.last().map(String::as_str).unwrap_or("-"));
    if let Some(pct) = cpu_pct {
        let _ = write!(summary, "; guest cpu {pct:.1}%");
    }
    let _ = write!(summary, "; host sockets to :80: {}", sockets.summary());

    let mut r = String::new();
    let _ = writeln!(r, "agent watchdog report for project {} ({})", s.id, s.ip);
    let _ = writeln!(r, "unix time: {}", crate::platform::unix_now());
    let _ = writeln!(r, "\n== probes (oldest first) ==");
    for p in s.probes {
        let _ = writeln!(r, "{p}");
    }
    let _ = writeln!(r, "\n== guest cpu (cgroup {}) ==", s.cgroup.display());
    match cpu_pct {
        Some(pct) => {
            let _ = writeln!(r, "{pct:.1}% of one cpu over {CPU_SAMPLE:?}");
        }
        None => {
            let _ = writeln!(r, "unavailable");
        }
    }
    for f in ["cpu.stat", "memory.current", "memory.events", "pids.current"] {
        if let Ok(v) = std::fs::read_to_string(s.cgroup.join(f)) {
            let _ = writeln!(r, "-- {f}\n{}", v.trim_end());
        }
    }
    let _ = writeln!(r, "\n== host sockets to {}:80 ==\n{}", s.ip, sockets.summary());
    let _ = writeln!(r, "\n== firecracker process ==");
    match s.fc_pid {
        Some(pid) => r.push_str(&process_report(pid)),
        None => r.push_str("no pid on record\n"),
    }
    let _ = writeln!(r, "\n== console.log tail ({}) ==", s.console_log.display());
    r.push_str(&console_tail(&s.console_log));

    let project_dir = dir.join(s.id);
    std::fs::create_dir_all(&project_dir)?;
    let path = project_dir.join(format!("agent-hang-{}.txt", crate::platform::unix_now()));
    std::fs::write(&path, r)?;
    prune(&project_dir, "agent-hang-");
    Ok((path, summary))
}

pub(crate) fn cpu_usage_usec(cgroup: &Path) -> Option<u64> {
    let stat = std::fs::read_to_string(cgroup.join("cpu.stat")).ok()?;
    stat.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))
        .and_then(|v| v.trim().parse().ok())
}

/// The Firecracker process's state, memory and each thread's name and scheduler state: vCPU
/// threads in `S` with an idle cgroup mean the guest is blocked, not spinning.
pub(crate) fn process_report(pid: u32) -> String {
    let base = PathBuf::from(format!("/proc/{pid}"));
    let Ok(status) = std::fs::read_to_string(base.join("status")) else {
        return format!("pid {pid}: not running\n");
    };
    let mut r = String::new();
    for l in status.lines() {
        if ["State:", "Threads:", "VmRSS:", "VmHWM:", "voluntary_ctxt_switches:", "nonvoluntary_ctxt_switches:"]
            .iter()
            .any(|k| l.starts_with(k))
        {
            let _ = writeln!(r, "{l}");
        }
    }
    let mut threads: Vec<(u32, String)> = std::fs::read_dir(base.join("task"))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .filter_map(|tid: u32| {
                    let stat = std::fs::read_to_string(base.join(format!("task/{tid}/stat"))).ok()?;
                    Some((tid, thread_line(&stat)?))
                })
                .collect()
        })
        .unwrap_or_default();
    threads.sort();
    for (tid, line) in threads {
        let _ = writeln!(r, "thread {tid}: {line}");
    }
    r
}

/// `comm state utime stime` from a `/proc/<pid>/task/<tid>/stat` line. The comm is in
/// parentheses and may itself contain spaces or parentheses, so split at the LAST `)`.
fn thread_line(stat: &str) -> Option<String> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let comm = &stat[open + 1..close];
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // After the comm: state(0) ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt
    // utime(11) stime(12).
    Some(format!(
        "{comm} state={} utime={} stime={}",
        rest.first()?,
        rest.get(11)?,
        rest.get(12)?
    ))
}

/// Counts, by TCP state, of the host's own sockets to `ip:port` (from the host's `/proc/net/tcp`).
#[derive(Debug, Default, PartialEq)]
pub(crate) struct SocketStates {
    pub established: usize,
    pub syn_sent: usize,
    pub other: usize,
}

impl SocketStates {
    fn summary(&self) -> String {
        format!(
            "{} established, {} syn-sent, {} other",
            self.established, self.syn_sent, self.other
        )
    }
}

fn host_sockets_to(ip: Ipv4Addr, port: u16) -> SocketStates {
    std::fs::read_to_string("/proc/net/tcp")
        .map(|t| count_sockets_to(&t, ip, port))
        .unwrap_or_default()
}

/// Parse `/proc/net/tcp` text: `rem_address` is `AABBCCDD:PPPP` with the address in host
/// (little-endian on x86) byte order, the port in hex; `st` is the hex TCP state.
pub(crate) fn count_sockets_to(table: &str, ip: Ipv4Addr, port: u16) -> SocketStates {
    let want = format!("{:08X}:{port:04X}", u32::from_ne_bytes(ip.octets()));
    let mut s = SocketStates::default();
    for line in table.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.get(2).is_none_or(|r| !r.eq_ignore_ascii_case(&want)) {
            continue;
        }
        match cols.get(3).copied() {
            Some("01") => s.established += 1,
            Some("02") => s.syn_sent += 1,
            _ => s.other += 1,
        }
    }
    s
}

/// The last [`CONSOLE_TAIL`] bytes of the console log, lossily decoded for the report.
pub(crate) fn console_tail(path: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return "unavailable\n".to_string();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(CONSOLE_TAIL)));
    let mut buf = Vec::new();
    let _ = f.take(CONSOLE_TAIL).read_to_end(&mut buf);
    defang(&String::from_utf8_lossy(&buf))
}

/// The console is guest-written: escape every control character but newline and tab, so a
/// report shown in an operator's terminal can't carry escape sequences (ANSI/OSC) into it.
fn defang(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() && c != '\n' && c != '\t' {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Keep the newest [`KEEP_REPORTS`] reports in `dir` that are named `<kind><unix>.txt`: one kind never
/// pushes out another's.
pub(crate) fn prune(dir: &Path, kind: &str) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut reports: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(kind) && n.ends_with(".txt"))
        })
        .collect();
    // Compare the numbers, not the strings.
    reports.sort_by_key(|p| {
        p.file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix(kind))
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(0)
    });
    let excess = reports.len().saturating_sub(KEEP_REPORTS);
    for p in &reports[..excess] {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_sockets_to_the_guest_port() {
        // 172.16.0.3 is 0x030010AC in x86 /proc byte order; port 80 is 0x0050.
        let table = "  sl  local_address rem_address   st tx_queue rx_queue\n\
           0: 010010AC:A1B2 030010AC:0050 02 00000000:00000000\n\
           1: 010010AC:A1B3 030010AC:0050 02 00000000:00000000\n\
           2: 010010AC:A1B4 030010AC:0050 01 00000000:00000000\n\
           3: 010010AC:A1B5 030010AC:0051 01 00000000:00000000\n\
           4: 010010AC:A1B6 040010AC:0050 01 00000000:00000000\n\
           5: 010010AC:A1B7 030010AC:0050 06 00000000:00000000\n";
        let ip: Ipv4Addr = "172.16.0.3".parse().unwrap();
        let want = SocketStates {
            established: 1,
            syn_sent: 2,
            other: 1,
        };
        if cfg!(target_endian = "little") {
            assert_eq!(count_sockets_to(table, ip, 80), want);
        }
    }

    #[test]
    fn thread_line_survives_odd_comms() {
        let stat = "123 (fc_vcpu 0) S 1 1 1 0 -1 4194560 10 0 0 0 55 66 0 0 20 0";
        assert_eq!(thread_line(stat).unwrap(), "fc_vcpu 0 state=S utime=55 stime=66");
        let stat = "9 (a) b)) R 1 1 1 0 -1 0 0 0 0 0 7 8";
        assert_eq!(thread_line(stat).unwrap(), "a) b) state=R utime=7 stime=8");
    }

    #[test]
    fn keeps_only_the_newest_reports() {
        let dir = std::env::temp_dir().join(format!("jk-watchdog-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for n in [5u64, 100, 7, 99, 1, 2, 3, 4, 6, 8, 9, 10] {
            std::fs::write(dir.join(format!("agent-hang-{n}.txt")), "").unwrap();
        }
        std::fs::write(dir.join("other.txt"), "").unwrap();
        prune(&dir, "agent-hang-");
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left.len(), KEEP_REPORTS + 1, "{left:?}");
        assert!(!left.contains(&"agent-hang-1.txt".to_string()));
        assert!(!left.contains(&"agent-hang-2.txt".to_string()));
        assert!(left.contains(&"agent-hang-100.txt".to_string()));
        assert!(left.contains(&"other.txt".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn console_control_characters_are_escaped() {
        assert_eq!(defang("ok\n\t\x1b]0;pwned\x07\r!"), "ok\n\t\\u{1b}]0;pwned\\u{7}\\r!");
    }

    #[test]
    fn console_tail_keeps_the_end() {
        let p = std::env::temp_dir().join(format!("jk-watchdog-console-{}", std::process::id()));
        let mut body = vec![b'a'; CONSOLE_TAIL as usize];
        body.extend_from_slice(b"THE END");
        std::fs::write(&p, &body).unwrap();
        let tail = console_tail(&p);
        assert_eq!(tail.len(), CONSOLE_TAIL as usize);
        assert!(tail.ends_with("THE END"));
        let _ = std::fs::remove_file(&p);
    }
}

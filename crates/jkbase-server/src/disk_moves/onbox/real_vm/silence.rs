//! What is kept of a guest whose writes don't come, before its test fails and removes everything.

use super::super::prefix;
use super::{confirmed, sh};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const FIRECRACKER: &str = "firecracker-v1.15.1-x86_64";
const JAILER: &str = "jailer-v1.15.1-x86_64";
/// For all of it, whatever hangs.
const MOST: Duration = Duration::from_secs(150);
/// For a look at one thing.
const LOOK: Duration = Duration::from_secs(5);
/// For the writes to go on after a pause and a resume.
const AWAKE: Duration = Duration::from_secs(20);

/// `$p` is Firecracker's pid. CPU time and switches tell a thread that spins from one that waits, by two looks.
const THREADS: &str = r#"for t in /proc/$p/task/*; do
    echo "-- $(cat $t/comm): state$(sed 's/.*)//' $t/stat | cut -c1-2), wchan $(cat $t/wchan), syscall $(cat $t/syscall), cpu/wait/slices $(cat $t/schedstat)"
    cat $t/stack
done; ls -l /proc/$p/fd; cat /proc/$p/io"#;
const DM: &str = "dmsetup info; dmsetup table; dmsetup status --noflush";
const BLOCK: &str = r#"losetup -a; cd /sys/block && for b in *; do
    [ "$(cat $b/size)" = 0 ] || echo "$b inflight $(cat $b/inflight) suspended $(cat $b/dm/suspended 2>&1) stat $(cat $b/stat)"
done"#;
/// Its own cgroup and those above.
const CGROUP: &str = r#"c=$(cut -d: -f3 /proc/$p/cgroup); while [ -n "$c" ] && [ "$c" != / ]; do
    cd /sys/fs/cgroup$c && grep . /dev/null cgroup.events cgroup.freeze *.pressure *.max *.events memory.current memory.stat cpu.stat io.stat pids.current 2>/dev/null
    c=${c%/*}
done"#;
const HOST: &str = "grep . /proc/pressure/* /proc/loadavg; cat /proc/meminfo; dmesg | tail -n 100";

/// A guest that has confirmed nothing after `was`. Its files are in `dir`, which stays.
#[derive(Clone)]
pub(crate) struct Silent {
    pub dir: PathBuf,
    /// What became of it, in words.
    pub said: String,
    log: PathBuf,
    was: usize,
    pid: Option<u32>,
}

impl Silent {
    /// All there is to see, then a pause and a resume. Within [`MOST`], also if a disk hangs.
    pub fn kept(log: &Path, was: usize) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}silent-{}-{n}", prefix(), std::process::id());
        let mut s = Self {
            dir: Path::new("/var/tmp").join(name),
            said: String::new(),
            log: log.into(),
            was,
            pid: None,
        };
        let (tx, rx) = mpsc::channel();
        let mut there = s.clone();
        std::thread::spawn(move || {
            std::fs::create_dir(&there.dir).unwrap();
            there.pid = writes_to(&there.log);
            there.look();
            std::thread::sleep(Duration::from_secs(1));
            there.look();
            let _ = tx.send((there.pid, there.wake()));
        });
        match rx.recv_timeout(MOST) {
            Ok((pid, said)) => (s.pid, s.said) = (pid, said),
            Err(e) => s.said = format!("looking at it came to no end: {e}"),
        }
        s
    }

    /// Changes nothing.
    pub fn look(&self) {
        self.keep_console();
        if self.pid.is_some() {
            self.see("threads", THREADS);
            self.see("cgroup", CGROUP);
        }
        self.see("dm", DM);
        self.see("block", BLOCK);
        self.see("host", HOST);
    }

    /// Whether its writes go on, by themselves or after a pause and a resume.
    pub fn wake(&self) -> String {
        let said = self.try_wake();
        self.look();
        self.note("so", &said);
        said
    }

    fn try_wake(&self) -> String {
        let info = self.api("GET", "/", "");
        // Into a file that its start named: [`firecracker_in`].
        self.api("PUT", "/actions", r#"{"action_type":"FlushMetrics"}"#);
        if let Some(sock) = self.socket() {
            let from = sock.with_file_name("metrics");
            self.see(
                "metrics",
                &format!("cp {} {}/metrics", from.display(), self.dir.display()),
            );
        }
        if self.goes_on(Duration::ZERO) {
            return "the writes went on by themselves".into();
        }
        // A pause it takes late, with no resume after it, would silence it for good.
        if !info.contains(" 200 ") {
            return match self.goes_on(AWAKE) {
                true => "Firecracker didn't answer, then the writes went on by themselves".into(),
                false => "Firecracker doesn't answer, and the writes did not go on".into(),
            };
        }
        let paused = self.api("PATCH", "/vm", r#"{"state":"Paused"}"#);
        let resumed = self.api("PATCH", "/vm", r#"{"state":"Resumed"}"#);
        woken(self.goes_on(AWAKE), &paused, &resumed)
    }

    fn goes_on(&self, within: Duration) -> bool {
        let until = Instant::now() + within;
        loop {
            if confirmed(&self.log) > self.was {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn keep_console(&self) {
        let (log, dir) = (self.log.display(), self.dir.display());
        self.see("console", &format!("cp {log} {dir}/console"));
    }

    /// Its API socket, through its own root: a jailed one's is in there.
    fn socket(&self) -> Option<PathBuf> {
        let pid = self.pid?;
        let args = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let args = String::from_utf8_lossy(&args).into_owned();
        let mut args = args.split('\0').skip_while(|a| *a != "--api-sock");
        let sock = args.nth(1)?.trim_start_matches('/');
        Some(PathBuf::from(format!("/proc/{pid}/root/{sock}")))
    }

    fn api(&self, method: &str, path: &str, body: &str) -> String {
        let Some(sock) = self.socket() else {
            return "no Firecracker".into();
        };
        let ask = format!(
            "curl -sS -m 4 -w ' %{{http_code}} in %{{time_total}} s' --unix-socket {} -X {method} http://localhost{path} -d '{body}' 2>&1",
            sock.display()
        );
        self.see(&format!("{method} {path} {body}"), &ask)
    }

    /// What `cmd` says, also into `state`. After [`LOOK`] it is left alone: one that waits for a stuck disk
    /// doesn't end even when killed.
    fn see(&self, what: &str, cmd: &str) -> String {
        let one = self.dir.join("one");
        let out = std::fs::File::create(&one).unwrap();
        let mut c = Command::new("sh");
        c.args(["-c", cmd]).process_group(0).stdin(Stdio::null());
        c.stderr(out.try_clone().unwrap()).stdout(out);
        if let Some(pid) = self.pid {
            c.env("p", pid.to_string());
        }
        let mut child = c.spawn().unwrap();
        let until = Instant::now() + LOOK;
        let mut end = "";
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > until {
                // SAFETY: no pointers; the group is the child's own, which wasn't waited for.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                end = "\n(cut off)";
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let said = String::from_utf8_lossy(&std::fs::read(&one).unwrap()).into_owned() + end;
        let _ = std::fs::remove_file(&one);
        self.note(what, &said);
        said.trim().into()
    }

    fn note(&self, what: &str, said: &str) {
        let at = sh("date -u +%T.%3N");
        let text = format!("=== {} {what}\n{said}\n", at.trim());
        let mut state = std::fs::File::options();
        let state = state.append(true).create(true);
        let mut state = state.open(self.dir.join("state")).unwrap();
        state.write_all(text.as_bytes()).unwrap();
    }
}

/// What a pause and a resume did, by what each call answered. One without an answer may be carried out late
/// or never, so that a silence after it may be the pause's own.
fn woken(went_on: bool, paused: &str, resumed: &str) -> String {
    let went = match went_on {
        true => "went on",
        false => "did not go on",
    };
    let calls = format!("a pause (answer: {paused}) and a resume (answer: {resumed})");
    if [paused, resumed].iter().all(|a| a.starts_with("204 ")) {
        return format!("the writes {went} after {calls}");
    }
    format!("unclear, as not both calls were done: the writes {went} after {calls}")
}

#[test]
fn a_pause_without_an_answer_leaves_it_unclear() {
    let (done, none) = ("204 in 0.001 s", "curl: (28) timed out 000 in 4.001 s");
    let said = woken(false, done, done);
    assert!(said.starts_with("the writes did not go on"), "{said}");
    for (paused, resumed) in [(none, none), (none, done), (done, none)] {
        let said = woken(false, paused, resumed);
        assert!(said.starts_with("unclear") && said.contains(none), "{said}");
    }
}

/// The Firecracker whose output `log` is.
fn writes_to(log: &Path) -> Option<u32> {
    let of = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
    let log = of(log)?;
    std::fs::read_dir("/proc").ok()?.flatten().find_map(|e| {
        let pid = e.file_name().to_str()?.parse().ok()?;
        (of(&e.path().join("fd/1"))? == log).then_some(pid)
    })
}

/// The release's Firecracker, with a file for its metrics beside its socket: it takes one only before the
/// boot. A script in `dir`.
pub(crate) fn firecracker_in(dir: &Path) -> PathBuf {
    let script = dir.join(FIRECRACKER);
    // Its second argument is the socket.
    let exec = r#"--metrics-path "${2%/*}/metrics" "$@""#;
    run_by(&script, &released(FIRECRACKER), exec);
    script
}

/// The same for a jail, in a directory of its own: the program itself, and a jailer that says so.
pub(crate) fn jailed_firecracker_in(dir: &Path) -> PathBuf {
    let dir = dir.join("release");
    let fc = dir.join(FIRECRACKER);
    // A server that comes after another has them.
    if !dir.exists() {
        std::fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(released(FIRECRACKER), &fc).unwrap();
        let exec = r#""$@" --metrics-path run/metrics"#;
        run_by(&dir.join(JAILER), &released(JAILER), exec);
    }
    fc
}

fn released(name: &str) -> PathBuf {
    PathBuf::from(std::env::var("JKB_FC_RELEASE").unwrap()).join(name)
}

fn run_by(script: &Path, bin: &Path, args: &str) {
    let text = format!("#!/bin/sh\nexec '{}' {args}\n", bin.display());
    std::fs::write(script, text).unwrap();
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755)).unwrap();
}

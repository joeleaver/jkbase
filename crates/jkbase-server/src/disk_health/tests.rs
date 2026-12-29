//! The rounds, on a host without real VMs.

use super::judge::tests::{device, still};
use super::judge::{Answer, Look, OwnDisk};
use super::vms::tests::vms_of;
use super::*;
use crate::agent_watchdog::probe::probe;
use crate::platform::VmLifecycle;
use crate::vm_test_host::{Host, until};
use std::io::Write;
use std::path::Path;

const APP: &str = "vmops-a";
const OTHER: &str = "vmops-b";

#[derive(Clone, Default)]
struct Kept(Arc<std::sync::Mutex<Vec<u8>>>);

impl Write for Kept {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(b)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Kept {
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        let to = self.clone();
        let sub = tracing_subscriber::fmt().with_ansi(false);
        crate::test_log::capture(sub.with_writer(move || to.clone()).finish())
    }

    fn count(&self, what: &str) -> usize {
        let log = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
        log.matches(what).count()
    }
}

fn found(verdict: Verdict) -> Outcome {
    let now = Instant::now();
    Outcome {
        verdict,
        took: Duration::from_secs(31),
        device: Some(device()),
        looks: vec![Look {
            at: now,
            answer: Answer::Open,
            signals: Some(still(now)),
        }],
        is_quiet: true,
    }
}

fn every_verdict() -> [Verdict; 11] {
    [
        Verdict::Well,
        Verdict::Busy,
        Verdict::Slow,
        Verdict::Host { own: false },
        Verdict::Host { own: true },
        Verdict::Guest,
        Verdict::Silent,
        Verdict::CantTell(Why::Changes),
        Verdict::Failed("full".into()),
        Verdict::CantTell(Why::Untried("taken".into())),
        Verdict::CantTell(Why::Unclear),
    ]
}

/// Nobody but Firecracker's `GET /` hears of a verdict: the VM, its process, its lock, its disk and the
/// platform's account of it are as before.
#[tokio::test]
async fn no_verdict_does_anything_to_a_vm() {
    let host = Host::new();
    for id in [APP, "vmops-a.db"] {
        let mut fc = host.run_vm(id).await;
        let guest = host.guest(id, &[]).await;
        let mut checks = Checks::new(Arc::new(vms_of(&host)));
        checks.round().await;
        let before = host.plat().await.vm_incarnations.current(id).unwrap();
        for verdict in every_verdict() {
            // Long enough for each rule that waits ten minutes: said again and again.
            for _ in 0..5 {
                let o = found(verdict.clone());
                let task = checks.asked.spawn(async move { o });
                checks.askers.insert(task.id(), (id.into(), before));
                until("it ends", async || {
                    checks.collect();
                    checks.askers.is_empty()
                })
                .await;
            }
        }
        let dir = host.dir.path().join("diagnostics/vmops-a");
        until("the report", async || reports(&dir) > 0).await;
        let plat = host.plat().await;
        assert_eq!(plat.vm_states.get(id), Some(&VmLifecycle::Running));
        assert_eq!(plat.vm_incarnations.current(id), Some(before));
        assert!(plat.vms.contains_key(id) && plat.disk_tokens.contains_key(id));
        assert!(!plat.vm_locks.is_taken(id) && plat.fc_stopping.is_empty());
        drop(plat);
        for asked in ["PATCH", "PUT", "actions", "drives", "snapshot"] {
            assert!(!guest.was_asked(asked), "{id}: {asked}");
        }
        assert_eq!(host.starts(), 0);
        let _ = std::fs::remove_dir_all(dir);
        assert!(!fc.killed(), "{id}");
    }
}

fn reports(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}

/// The watchdog's probe asks what it always did, on a connection of its own, and is answered at once
/// while the question about the disk is not.
#[tokio::test]
async fn the_watchdogs_probe_neither_waits_nor_changes() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let guest = host.guest(APP, &["disk="]).await;
    let mut checks = Checks::new(Arc::new(vms_of(&host)));
    checks.round().await;
    checks.records.hurry();
    checks.round().await;
    until("it is asked", async || guest.was_asked("disk=")).await;
    let slot = host.plat().await.store.get_vm_allocation(APP).unwrap();
    let ip = slot.unwrap().ip;
    let (ip, port) = ip.split_once(':').unwrap();
    let began = std::time::Instant::now();
    assert!(probe(ip, port.parse().unwrap()).await.answered());
    assert!(began.elapsed() < Duration::from_secs(1));
    assert!(guest.was_asked("GET /_jkbase/health HTTP/1.0"));
    assert!(!checks.asked.is_empty());
}

/// One asker per VM, and a VM that stalls keeps none of the others'.
#[tokio::test]
async fn a_vm_that_stalls_holds_up_no_other() {
    let host = Host::new();
    let _fcs = (host.run_vm(APP).await, host.run_vm(OTHER).await);
    let stalls = host.guest(APP, &["disk="]).await;
    let other = host.guest(OTHER, &[]).await;
    let mut checks = Checks::new(Arc::new(vms_of(&host)));
    checks.round().await;
    for _ in 0..3 {
        checks.records.hurry();
        let began = std::time::Instant::now();
        checks.round().await;
        assert!(began.elapsed() < Duration::from_secs(1), "a round waits");
        let ids: Vec<_> = checks.askers.values().map(|(id, _)| id.clone()).collect();
        assert_eq!(ids.iter().filter(|id| *id == APP).count(), 1);
        until("the other is done", async || {
            checks.collect();
            checks.askers.values().all(|(id, _)| id != OTHER)
        })
        .await;
    }
    assert!(stalls.was_asked("disk=") && other.was_asked("disk="));
    // Its VM gone, so is the check, and what is known of it.
    host.plat().await.vm_states.remove(APP);
    until("it ends", async || {
        checks.round().await;
        checks.askers.is_empty()
    })
    .await;
    checks.round().await;
    assert_eq!(checks.records.sizes().0, 1);
}

#[tokio::test]
async fn a_check_that_panics_ends_only_itself() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let mut checks = Checks::new(Arc::new(vms_of(&host)));
    checks.round().await;
    checks.records.hurry();
    let n = host.plat().await.vm_incarnations.current(APP).unwrap();
    let due = |c: &mut Checks| c.records.due(&[(APP.into(), n)], Instant::now(), |_| ROUND);
    assert_eq!(due(&mut checks).len(), 1);
    assert_eq!(due(&mut checks).len(), 0);
    let task = checks.asked.spawn(async { panic!("the test's") });
    checks.askers.insert(task.id(), (APP.into(), n));
    until("it is given up", async || {
        checks.collect();
        checks.askers.is_empty()
    })
    .await;
    checks.records.hurry();
    assert_eq!(due(&mut checks).len(), 1);
}

/// The host's own write hangs: no round, no check and no lock waits for it, and no report is begun.
#[tokio::test]
async fn a_host_whose_disk_hangs_hangs_nothing_else() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let _guest = host.guest(APP, &["disk="]).await;
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    let own = HostDisk::with(host.dir.path(), move |_| {
        let _ = wait.lock().unwrap().recv();
        Ok(())
    });
    let vms = Arc::new(Vms::new(host.planes.platform.clone(), own));
    let mut checks = Checks::new(vms.clone());
    checks.round().await;
    checks.records.hurry();
    checks.round().await;
    until("the host's write", async || vms.own_disk.waits().is_some()).await;
    let began = std::time::Instant::now();
    checks.round().await;
    drop(host.plat().await);
    let n = host.plat().await.vm_incarnations.current(APP).unwrap();
    report::write(vms.clone(), APP.into(), n, found(Verdict::Guest)).await;
    assert!(began.elapsed() < Duration::from_secs(1));
    assert_eq!(reports(&host.dir.path().join("diagnostics/vmops-a")), 0);
    assert!(matches!(
        vms.own_disk.ask(Instant::now()),
        OwnDisk::Waits(_)
    ));
    drop(go);
}

#[tokio::test]
async fn a_report_is_of_the_vm_that_was_looked_at() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let _guest = host.guest(APP, &[]).await;
    let vms = Arc::new(vms_of(&host));
    let n = host.plat().await.vm_incarnations.current(APP).unwrap();
    let dir = host.dir.path().join("diagnostics/vmops-a");
    report::write(vms.clone(), APP.into(), n + 1, found(Verdict::Guest)).await;
    assert_eq!(reports(&dir), 0);
    report::write(vms, APP.into(), n, found(Verdict::Guest)).await;
    let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap();
    let text = std::fs::read_to_string(file.path()).unwrap();
    for part in [
        "(App)",
        "Guest",
        "Open; cpu",
        "7:3",
        "Threads:",
        "console.log",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
}

#[test]
fn one_alert_for_the_host_and_one_when_it_is_over() {
    let log = Kept::default();
    let _log = log.capture();
    let (alert, over) = ("the host's disk doesn't answer", "answers again");
    let now = Instant::now();
    let mut host = HostAlert::new(now);
    let short = HANG - Duration::from_millis(1);
    for waits in [None, Some(Duration::ZERO), Some(short), None] {
        host.look(waits, now);
    }
    assert_eq!((log.count(alert), log.count(over)), (0, 0));
    for _ in 0..50 {
        host.look(Some(HANG), now);
    }
    assert_eq!((log.count(alert), log.count(over)), (1, 0));
    host.look(None, now);
    host.look(None, now);
    assert_eq!((log.count(alert), log.count(over)), (1, 1));
    // It comes and goes: bounded, and a hang that lasts is said in the end.
    for _ in 0..50 {
        host.look(Some(HANG), now);
        host.look(None, now);
    }
    assert_eq!(log.count(alert), records::LINES as usize);
    host.look(Some(HANG), now + Duration::from_secs(3601));
    assert_eq!(log.count(alert), records::LINES as usize + 1);
}

#[test]
fn each_kind_has_its_line_and_says_that_nothing_was_done() {
    let say = |line| Say {
        line,
        ..Say::default()
    };
    let told = |v: Verdict, s: Say| {
        let log = Kept::default();
        let _log = log.capture();
        tell("shop.db", &found(v), &s);
        String::from_utf8(log.0.lock().unwrap().clone()).unwrap()
    };
    assert_eq!(told(Verdict::Guest, Say::default()), "");
    for (kind, v) in [
        (Kind::Host, Verdict::Host { own: false }),
        (Kind::Guest, Verdict::Guest),
        (Kind::Silent, Verdict::Silent),
    ] {
        let line = told(v, say(Some(Some(kind))));
        for part in ["ERROR", "shop.db", "Db", kind.word(), "nothing is done"] {
            assert!(line.contains(part), "{part}: {line}");
        }
        assert_eq!(line.lines().count(), 1);
    }
    let failed = Verdict::Failed("full".into());
    assert!(told(failed, say(Some(Some(Kind::Failed)))).contains("full"));
    let untried = Verdict::CantTell(Why::Untried("taken".into()));
    assert!(told(untried, say(Some(Some(Kind::Untried)))).contains("taken"));
    assert!(told(Verdict::Slow, say(Some(Some(Kind::Slow)))).contains("slow"));
    assert!(told(Verdict::Well, say(Some(None))).contains("answers again"));
    let would = Say {
        would_restart: true,
        ..Say::default()
    };
    assert!(told(Verdict::Guest, would).contains("it was not"));
}

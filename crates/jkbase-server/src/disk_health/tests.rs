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
        jkbase_test_log::capture(sub.with_writer(move || to.clone()).finish())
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

/// A check of `id` ends with `verdict`, and is heard of.
async fn hear(checks: &mut Checks, id: &str, incarnation: u64, verdict: Verdict) {
    hear_at(checks, id, incarnation, verdict, Instant::now()).await;
}

async fn hear_at(checks: &mut Checks, id: &str, incarnation: u64, verdict: Verdict, now: Instant) {
    hear_of(checks, (id, incarnation), verdict, None, now).await;
}

async fn hear_of(
    checks: &mut Checks,
    (id, incarnation): (&str, u64),
    verdict: Verdict,
    no_steps: Option<NoSteps>,
    now: Instant,
) {
    let o = found(verdict);
    let task = checks.asked.spawn(async move { Heard::Check(o, no_steps) });
    checks.askers.insert(task.id(), (id.into(), incarnation));
    until("it ends", async || {
        checks.collect_at(now);
        checks.askers.is_empty()
    })
    .await;
}

/// The last questions may end with "guest" after the check was turned off.
#[tokio::test]
async fn turned_off_it_begins_no_step() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let guest = host.guest(APP, &[]).await;
    let mut checks = Checks::new(Arc::new(vms_of(&host)));
    checks.round().await;
    let n = host.plat().await.vm_incarnations.current(APP).unwrap();
    let log = Kept::default();
    let _log = log.capture();
    checks.vms.turn(true);
    hear(&mut checks, APP, n, Verdict::Guest).await;
    assert_eq!(log.count("the check was turned off"), 1);
    assert!(!guest.was_asked("disk="));
    // No step is taken without the hang's report, which is written meanwhile.
    until("the report is written", async || {
        checks.collect();
        checks.reports.is_empty()
    })
    .await;
    // As it would have.
    checks.vms.turn(false);
    hear(&mut checks, APP, n, Verdict::Guest).await;
    assert!(guest.was_asked("disk="));
}

/// Only "guest" has the VM looked at once more, for a step, and as this guest doesn't hang, none is taken.
/// Nobody but Firecracker's `GET /` hears of any other verdict. The VM, its process, its lock, its disk and
/// the platform's account of it are as before.
#[tokio::test]
async fn no_verdict_but_guest_comes_near_a_step_and_none_restarts() {
    let host = Host::new();
    for id in [APP, "vmops-a.db"] {
        let mut fc = host.run_vm(id).await;
        let guest = host.guest(id, &[]).await;
        let mut checks = Checks::new(Arc::new(vms_of(&host)));
        checks.round().await;
        let before = host.plat().await.vm_incarnations.current(id).unwrap();
        let log = Kept::default();
        let logs = log.capture();
        let mut now = Instant::now();
        let mut may_ask = false;
        for verdict in every_verdict() {
            may_ask |= verdict == Verdict::Guest;
            // Long enough for each rule that waits ten minutes.
            for _ in 0..5 {
                now += records::LASTS / 2;
                hear_at(&mut checks, id, before, verdict.clone(), now).await;
            }
            assert_eq!(guest.was_asked("disk="), may_ask, "{id}: {verdict:?}");
        }
        drop(logs);
        // Once for "guest" and "silent", which follow each other.
        let would = log.count("would have restarted this VM");
        assert_eq!(would, usize::from(id != APP), "{id}");
        assert_eq!(log.count("slow for 10 minutes"), 1, "{id}");
        let dir = host.dir.path().join("diagnostics/vmops-a");
        until("the reports' end", async || {
            checks.collect();
            checks.reports.is_empty()
        })
        .await;
        assert!(reports(&dir) > 0);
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
        assert!(!fc.killed_within(Duration::from_millis(100)), "{id}");
    }
}

/// What the mail keeper restarts a VM by: the last verdict is "guest", no step is left, and the hang has its
/// report.
#[tokio::test]
async fn only_a_guest_that_no_step_is_left_for_is_left_hung() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let _guest = host.guest(APP, &[]).await;
    let n = host.plat().await.vm_incarnations.current(APP).unwrap();
    let (ever, soon) = (NoSteps::Ever("had them"), NoSteps::Now("changes"));
    for verdict in every_verdict() {
        let mut checks = Checks::new(Arc::new(vms_of(&host)));
        let hear = async |checks: &mut Checks, verdict, no_steps| {
            hear_of(checks, (APP, n), verdict, Some(no_steps), Instant::now()).await;
            until("the report's end", async || {
                checks.collect();
                checks.reports.is_empty()
            })
            .await;
            checks.vms.left.has(APP, n)
        };
        checks.round().await;
        assert!(!hear(&mut checks, Verdict::Guest, ever).await, "no report");
        assert!(hear(&mut checks, Verdict::Guest, ever).await);
        assert!(!checks.vms.left.has(APP, n + 1), "another VM");
        assert!(!hear(&mut checks, Verdict::Guest, soon).await);
        assert!(hear(&mut checks, Verdict::Guest, ever).await);
        let is_guest = verdict == Verdict::Guest;
        let said = format!("{verdict:?}");
        assert_eq!(hear(&mut checks, verdict, ever).await, is_guest, "{said}");
        checks.vms.turn(true);
        assert!(!hear(&mut checks, Verdict::Guest, ever).await, "off");
        let _ = std::fs::remove_dir_all(host.dir.path().join("diagnostics"));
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

/// Another number would begin the mover's question anew.
#[tokio::test]
async fn a_vm_that_a_move_asks_is_left_out() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let guest = host.guest(APP, &[]).await;
    let mut checks = Checks::new(Arc::new(vms_of(&host)));
    let turn = checks.vms.turns.take(APP).await;
    let round = async |checks: &mut Checks| {
        checks.round().await;
        checks.records.hurry();
        checks.round().await;
        until("it is done", async || {
            checks.collect();
            checks.askers.is_empty()
        })
        .await;
    };
    round(&mut checks).await;
    assert!(!guest.was_asked("disk="));
    drop(turn);
    round(&mut checks).await;
    assert!(guest.was_asked("disk="));
}

/// While the file is there, or can't be looked for, no VM is asked. A question on its way goes on to its
/// end, and until then its VM isn't asked again.
#[tokio::test]
async fn a_file_turns_it_off_and_on_again() {
    let host = Host::new();
    let _fcs = (host.run_vm(APP).await, host.run_vm(OTHER).await);
    let stalls = host.guest(APP, &["disk="]).await;
    let other = host.guest(OTHER, &[]).await;
    let mut checks = Checks::new(Arc::new(vms_of(&host)));
    checks.round().await;
    let file = host.dir.path().join(vms::OFF_FILE);
    std::fs::write(&file, "").unwrap();
    checks.records.hurry();
    checks.round().await;
    assert!(checks.asked.is_empty() && !other.was_asked("disk="));
    std::fs::remove_file(&file).unwrap();
    checks.round().await;
    checks.records.hurry();
    checks.round().await;
    until("they are asked", async || {
        stalls.was_asked("disk=") && other.was_asked("disk=")
    })
    .await;
    // A link to itself.
    std::os::unix::fs::symlink(&file, &file).unwrap();
    until("the other's ends", async || {
        checks.round().await;
        checks.askers.len() == 1
    })
    .await;
    assert!(checks.vms.is_off());
    std::fs::remove_file(&file).unwrap();
    checks.round().await;
    assert!(checks.vms.is_off() && checks.askers.len() == 1);
    checks.asked.abort_all();
    until("it is on again", async || {
        checks.round().await;
        !checks.vms.is_off()
    })
    .await;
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

/// The host's own write hangs: no round, no check and no lock waits for it, and no report is begun once it
/// has for a while.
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
    let dir = host.dir.path().join("diagnostics/vmops-a");
    let write = || report::write(vms.clone(), APP.into(), n, found(Verdict::Guest));
    // Under way is not hanging.
    assert!(write().await.is_some());
    assert_eq!(reports(&dir), 1);
    assert!(began.elapsed() < Duration::from_secs(1));
    until("the host is in doubt", async || {
        vms.own_disk.waits().unwrap() >= check::DOUBT
    })
    .await;
    let log = Kept::default();
    let _log = log.capture();
    assert!(write().await.is_none());
    assert_eq!((reports(&dir), log.count("no report now")), (1, 1));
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
    let other = report::write(vms.clone(), APP.into(), n + 1, found(Verdict::Guest));
    assert_eq!(other.await, None);
    assert_eq!(reports(&dir), 0);
    let path = report::write(vms.clone(), APP.into(), n, found(Verdict::Guest));
    let path = path.await.unwrap();
    report::add(&vms.aside, APP, path.clone(), "a step".into()).await;
    let gone = dir.join("gone");
    report::add(&vms.aside, APP, gone.clone(), "a step".into()).await;
    assert!(!gone.exists());
    let text = std::fs::read_to_string(path).unwrap();
    assert!(text.ends_with(" a step\n"), "{text}");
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

/// An app and its database hang at once.
#[tokio::test]
async fn each_vm_of_a_project_has_its_own_report() {
    let host = Host::new();
    let db = "vmops-a.db";
    let _fcs = (host.run_vm(APP).await, host.run_vm(db).await);
    let _guests = (host.guest(APP, &[]).await, host.guest(db, &[]).await);
    let vms = Arc::new(vms_of(&host));
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let hangs = move || wait.recv();
    let short = Duration::from_millis(10);
    let late = vms.aside.try_run(report::slot(APP), short, hangs).await;
    assert_eq!(late, Err(aside::NotDone::Late));
    let log = Kept::default();
    let _log = log.capture();
    let write = async |id: &str| {
        let n = host.plat().await.vm_incarnations.current(id).unwrap();
        report::write(vms.clone(), id.into(), n, found(Verdict::Guest))
            .await
            .is_some()
    };
    assert!(write(db).await, "it waits for the app's");
    assert!(!write(APP).await);
    assert_eq!(log.count("an earlier one of this VM"), 1);
    drop(go);
    until("the app's", async || write(APP).await).await;
    assert_eq!(reports(&host.dir.path().join("diagnostics/vmops-a")), 2);
}

#[tokio::test]
async fn a_report_that_failed_is_written_at_the_next_check() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let _guest = host.guest(APP, &[]).await;
    let mut checks = Checks::new(Arc::new(vms_of(&host)));
    checks.round().await;
    let n = host.plat().await.vm_incarnations.current(APP).unwrap();
    let all = host.dir.path().join("diagnostics");
    let _ = std::fs::remove_dir_all(&all);
    std::fs::write(&all, "in the way").unwrap();
    for _ in 0..3 {
        hear(&mut checks, APP, n, Verdict::Guest).await;
        until("the report's end", async || {
            checks.collect();
            checks.reports.is_empty()
        })
        .await;
        if all.is_file() {
            std::fs::remove_file(&all).unwrap();
        } else {
            assert_eq!(reports(&all.join(APP)), 1);
        }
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
fn one_alert_for_all_vms_that_the_host_holds_up() {
    let log = Kept::default();
    let _log = log.capture();
    let (alert, over) = ("holds up VMs' disks", "no VM's disk any more");
    let now = Instant::now();
    let mut held_up = HeldUp::new(now);
    let mut said = |vms, now| {
        held_up.look(vms, now);
        (log.count(alert), log.count(over))
    };
    assert_eq!(said(0, now), (0, 0));
    // As one check after the other finds it.
    for (vms, alerts) in [(1, 1), (1, 1), (2, 2), (3, 3), (2, 3), (3, 3), (5, 4)] {
        assert_eq!(said(vms, now), (alerts, 0), "{vms}");
    }
    assert_eq!(said(0, now), (4, 1));
    // Begun again it is said again, also with fewer: the last line was that it is over.
    assert_eq!(said(4, now), (5, 1));
    assert_eq!(said(0, now), (5, 2));
    // On and off it uses up the limit, but not the line for many more.
    for _ in 0..50 {
        said(1, now);
        said(0, now);
    }
    let (alerts, overs) = said(9, now);
    assert_eq!(alerts, 2 + records::LINES as usize);
    assert_eq!(said(10, now), (alerts + 1, overs));
    let later = now + records::HOUR;
    assert_eq!(said(1, later), (alerts + 2, overs));
    assert_eq!(said(1, later), (alerts + 2, overs));
    assert_eq!(said(0, later), (alerts + 2, overs + 1));
}

#[test]
fn each_kind_has_its_line_and_says_what_is_done() {
    let say = |line| Say {
        line,
        ..Say::default()
    };
    let told_with = |v: Verdict, s: Say, no_steps| {
        let log = Kept::default();
        let _log = log.capture();
        tell("shop.db", &found(v), &s, no_steps);
        String::from_utf8(log.0.lock().unwrap().clone()).unwrap()
    };
    let told = |v, s| told_with(v, s, None);
    assert_eq!(told(Verdict::Guest, Say::default()), "");
    let had = told_with(
        Verdict::Guest,
        say(Some(Some(Kind::Guest))),
        Some("had them"),
    );
    assert!(had.contains("had them") && !had.contains("pause"), "{had}");
    let nothing = "nothing is done";
    for (kind, v, level, what, then) in [
        (
            Kind::Host,
            Verdict::Host { own: false },
            "INFO",
            "the host holds up",
            nothing,
        ),
        (
            Kind::Guest,
            Verdict::Guest,
            "ERROR",
            "disk doesn't answer",
            "a pause and resume",
        ),
        (
            Kind::Silent,
            Verdict::Silent,
            "WARN",
            "agent doesn't answer",
            nothing,
        ),
    ] {
        let line = told(v, say(Some(Some(kind))));
        for part in [level, what, "shop.db", "Db", kind.word(), then] {
            assert!(line.contains(part), "{part}: {line}");
        }
        assert_eq!(line.lines().count(), 1);
    }
    let failed = Verdict::Failed("full".into());
    assert!(told(failed, say(Some(Some(Kind::Failed)))).contains("full"));
    let untried = Verdict::CantTell(Why::Untried("taken".into()));
    assert!(told(untried, say(Some(Some(Kind::Untried)))).contains("taken"));
    assert!(told(Verdict::Slow, say(Some(Some(Kind::Slow)))).contains("slow"));
    assert!(told(Verdict::Well, say(Some(None))).contains("is well again"));
    let would = Say {
        would_restart: true,
        ..Say::default()
    };
    assert!(told(Verdict::Guest, would).contains("it was not"));
}

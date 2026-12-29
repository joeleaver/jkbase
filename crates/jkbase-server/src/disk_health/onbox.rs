//! The whole check against one real microVM, its image on a device that the test makes slow or stops.
//! Every part has its turn whatever the ones before it showed; what was wrong is told at the end.

use super::check::{Before, Outcome, World, check};
use super::judge::{Answer, HANG, OWN_WRITES, OwnDisk, Signals, Verdict, cpu_between};
use super::own_disk::HostDisk;
use super::report;
use super::vms::Vms;
use crate::build_orchestrator::onbox::disk_check::{GUEST, TAP, app, app_does, boot, up};
use crate::disk_copier::DiskCopier;
use crate::disk_copier::onbox::jailed::slow::Slow;
use crate::disk_recovery::onbox::record;
use crate::handoff;
use crate::offsite::disk_answers::Refused;
use crate::offsite::disk_copy::{Devices, NotFrozen};
use crate::platform::{PlatformState, RUNTIME_CGROUP_PARENT, VmLifecycle};
use futures_util::FutureExt;
use jkbase_control::store::{Store, VmAllocation};
use jkbase_substrate::disk_copy::loop_open_by;
use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

mod steps;

/// How long the writer takes to fill what the host's cache takes of a slow or stopped device.
const CACHE_FILLS: Duration = Duration::from_secs(15);

/// Added to each request at the most, in ms.
const SLOWEST: u32 = 3000;

const ID: &str = "jkdisk";
/// A commit of the guest's file system and the host's own writeback, with time to spare.
const WRITTEN_BACK: Duration = Duration::from_secs(45);
const HANGS_FOR: Duration = Duration::from_secs(180);
/// All parts of a test together: about 15 minutes, and 7 for those of [`steps`], which are a test of their own
/// as both don't fit. With every wait at its longest they would take more, and what isn't tried by then is
/// told. Whoever runs the test ends it after 25, and the clean-up takes 4 at most.
const LONGEST_RUN: Duration = Duration::from_secs(20 * 60);
/// A look after a move, and the way back.
const COPY_ENDS: Duration = Duration::from_secs(120);
/// How long the VM's CPU is watched for a number.
const WATCHED: Duration = Duration::from_secs(20);

/// Writes until told to stop, more than the host lets anybody leave unwritten.
const WRITER: &str = "rm -f /data/stop; (while ! test -e /data/stop; do dd if=/dev/zero of=/data/f bs=1M count=64 conv=fsync; done) </dev/null >/dev/null 2>&1 &";

/// Has the guest's CPU for itself until told to stop, and nothing to do with the disk.
const SPINNER: &str =
    "rm -f /tmp/still; (while ! test -e /tmp/still; do :; done) </dev/null >/dev/null 2>&1 &";

/// The VM's loop takes little that is unwritten, as the disk below it does (`Slow::mount`): its writers
/// would else go on in the host's memory, of which the whole image is a small part. Until it is dropped,
/// as the loop is the next one's too.
struct TakesLittle<'a>(PathBuf, &'a Run);

impl<'a> TakesLittle<'a> {
    fn of(run: &'a Run) -> Self {
        let bdi = Path::new("/sys/block").join(run.disk.file_name().unwrap());
        let takes = Self(bdi.join("bdi"), run);
        std::fs::write(takes.0.join("strict_limit"), "1").unwrap();
        std::fs::write(takes.0.join("max_bytes"), (16 << 20).to_string()).unwrap();
        takes
    }
}

impl Drop for TakesLittle<'_> {
    fn drop(&mut self) {
        for (what, usual) in [("strict_limit", "0"), ("max_ratio", "100")] {
            if let Err(e) = std::fs::write(self.0.join(what), usual) {
                (self.1).note(&format!("{what} of {} stays: {e}", self.0.display()));
            }
        }
    }
}

/// Decides whether the steps that a verdict may lead to can be built on it, or the rules need another
/// signal first: a host's disk that stops gives "host", a slow one never "guest", a guest that hangs on a
/// host with nothing to do "guest"; the check's own write stays within what is allowed for it. And that
/// nothing at all happens to the VM. The CPU it uses and waits for in each state is printed: the limits in
/// `judge` rest on it.
///
///   As `the_agent_tells_of_its_disk`, with dmsetup and losetup; as root:
///   tools/onbox-ns.sh <test-bin> --ignored --nocapture a_real_disk_that_hangs_is_told_from_a_slow_one
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs KVM + root + a static busybox + the musl agent + dmsetup + a netns"]
async fn a_real_disk_that_hangs_is_told_from_a_slow_one() {
    with_a_vm(|run| async move { run.look().await }).await;
}

/// That a copy goes by the check: one of a well guest counts, and one that hangs comes back and isn't moved
/// again. A test of its own, as the other's parts take long.
///
///   As that one; as root:
///   tools/onbox-ns.sh <test-bin> --ignored --nocapture a_copy_goes_by_the_disk_check
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs KVM + root + a static busybox + the musl agent + dmsetup + a netns"]
async fn a_copy_goes_by_the_disk_check() {
    with_a_vm(|run| async move {
        if !run.tried("the boot", up()).await {
            return;
        }
        // What the boot wrote is on the device by then, or a freeze would look slow.
        app_does("sync").await;
        tokio::time::sleep(WRITTEN_BACK).await;
        run.part("copied", run.copied(false)).await;
    })
    .await;
}

/// `parts` with a VM of their own, whose image is on a device that can be slowed and stopped. Fails at the
/// end if anything was wrong.
async fn with_a_vm<F>(parts: impl FnOnce(Arc<Run>) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let dir = tempfile::Builder::new()
        .prefix("jkdisk-")
        .tempdir()
        .unwrap();
    let on = dir.path().join("jkdh");
    std::fs::create_dir(&on).unwrap();
    // Dropped after all that has a file on it.
    let slow = Arc::new(StdMutex::new(Slow::mount(&on)));
    let has_parent = Path::new(RUNTIME_CGROUP_PARENT).exists();

    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    store
        .create_project(&crate::vm_test_host::project(ID))
        .unwrap();
    let slot = VmAllocation {
        project_id: ID.into(),
        ip: GUEST.into(),
        tap_device: TAP.into(),
        mac: String::new(),
        host_id: "test-host".into(),
        placement_epoch: 0,
        held_since: None,
    };
    store.save_vm_allocation(&slot).unwrap();
    let mut plat = PlatformState::for_test(&on, store);
    let lease = crate::ha_lease::DISK_LEASE_TTL;
    let token = plat.lease.acquire(ID, "test-host", lease).await.unwrap();
    plat.data_disk.ensure(ID, 256 << 20).await.unwrap();
    let disk = plat.data_disk.attach_rwo(ID, &token).await.unwrap();
    let vm = boot(
        dir.path(),
        ID,
        disk.path.clone(),
        Some(PathBuf::from(RUNTIME_CGROUP_PARENT)),
    )
    .await;
    let pid = vm.pid();
    // As after a real boot: without it a move takes the VM for one that is being stopped.
    let fc = vm.process().unwrap();
    let rec = record(ID, fc.pid, fc.starttime, &disk.path);
    handoff::write(&jkbase_common::vm_paths::run(&on, ID), ID, &rec).unwrap();
    // And as after one: until then the server itself holds the loop, and no copy could leave it.
    plat.data_disk
        .set_writer_pid(ID, &token, fc.pid)
        .await
        .unwrap();
    plat.disk_tokens.insert(ID.into(), token);
    plat.vms.insert(ID.into(), vm);
    plat.vm_states.insert(ID.into(), VmLifecycle::Running);
    plat.vm_incarnations.commit(ID);
    let incarnation = plat.vm_incarnations.current(ID).unwrap();
    let platform = Arc::new(Mutex::new(plat));

    let run = Arc::new(Run {
        platform: platform.clone(),
        // Its own writes go to a disk that is well, so that only the VM's own signals tell.
        by_signals: Arc::new(Vms::new(platform.clone(), HostDisk::new(dir.path()))),
        // As the server's: in the data directory, on the same disk as the images.
        as_served: Vms::new(platform.clone(), HostDisk::new(&on)),
        slow: slow.clone(),
        disk: disk.path,
        incarnation,
        wrong: StdMutex::default(),
    });
    // Its own task, so that the VM is stopped whatever fails.
    let parts = tokio::time::timeout(LONGEST_RUN, parts(run.clone()));
    match tokio::spawn(parts).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => run.note("the parts took too long, some weren't tried"),
        Err(e) => run.note(&format!("the test itself: {e}")),
    }
    run.tried("the device", async { run.device_is_well() })
        .await;
    run.tried("the copies", run.copies_are_over()).await;
    let mut plat = platform.lock().await;
    let same = plat.vm_incarnations.current(ID) == Some(incarnation)
        && plat.vm_states.get(ID) == Some(&VmLifecycle::Running)
        && plat.vms[ID].pid() == pid;
    if !same {
        run.note("something but the steps and a copy was done to the VM");
    }
    if let Err(e) = plat.vms.get_mut(ID).unwrap().stop().await {
        run.note(&format!("the VM doesn't stop: {e:#}"));
    }
    if let Err(e) = plat.data_disk.detach(ID).await {
        run.note(&format!("its disk isn't let go: {e:#}"));
    }
    // For a look after a move that goes on: it ends with its VM.
    plat.vms.remove(ID);
    if !has_parent {
        let _ = std::fs::remove_dir(RUNTIME_CGROUP_PARENT);
    }
    let mut wrong = std::mem::take(&mut *run.wrong());
    // The lease's files are on the slow file system, which goes only without them.
    drop((run, plat));
    let until = Instant::now() + Duration::from_secs(30);
    while Arc::strong_count(&platform) > 1 && Instant::now() < until {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if Arc::strong_count(&platform) > 1 {
        wrong.push("somebody still looks at the VM that is gone".into());
    }
    drop(platform);
    if let Err(why) = std::panic::catch_unwind(AssertUnwindSafe(|| drop(slow))) {
        wrong.push(panicked_with(&*why).into());
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

fn panicked_with(why: &(dyn Any + Send)) -> &str {
    let text = why.downcast_ref::<String>().map(String::as_str);
    text.or_else(|| why.downcast_ref::<&str>().copied())
        .unwrap_or("a panic")
}

/// What a look saw, and the VM's CPU since the one before.
fn signs(o: &Outcome) -> String {
    let mut said = String::new();
    let mut before: Option<&Signals> = None;
    for (answer, s) in (o.looks.iter()).filter_map(|l| Some((&l.answer, l.signals.as_ref()?))) {
        let cpu = before.map(|b| cpu_said(b, s)).unwrap_or_default();
        said += &format!("\n    {answer:?} {cpu} {s:?}");
        before = Some(s);
    }
    said
}

fn cpu_said(a: &Signals, b: &Signals) -> String {
    match cpu_between(a, b) {
        Some(c) => format!(
            "[of a CPU: used {:.1}%, waited for {:.1}%]",
            c.used * 100.0,
            c.waited * 100.0
        ),
        None => "[its CPU can't be told]".into(),
    }
}

async fn asked(vms: &Vms, when: &str) -> Outcome {
    let o = check(vms, ID, &Before::default()).await;
    println!(
        "[check] {when}: {:?} after {:?}{}",
        o.verdict,
        o.took,
        signs(&o)
    );
    o
}

struct Run {
    platform: Arc<Mutex<PlatformState>>,
    by_signals: Arc<Vms>,
    as_served: Vms,
    slow: Arc<StdMutex<Slow>>,
    disk: PathBuf,
    incarnation: u64,
    wrong: StdMutex<Vec<String>>,
}

impl Run {
    fn wrong(&self) -> MutexGuard<'_, Vec<String>> {
        self.wrong.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn slow(&self) -> MutexGuard<'_, Slow> {
        self.slow.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Said at once too, should the test be killed.
    fn note(&self, what: &str) {
        println!("[check] WRONG: {what}");
        self.wrong().push(what.into());
    }

    fn expect(&self, when: &str, o: &Outcome, is_right: bool, expected: &str) {
        if !is_right {
            let (is, signs) = (&o.verdict, signs(o));
            self.note(&format!("{when}: {is:?}, not {expected}{signs}"));
        }
    }

    /// Whether `work` came to its end; what it panicked with is noted.
    async fn tried(&self, name: &str, work: impl Future<Output = ()>) -> bool {
        let Err(why) = AssertUnwindSafe(work).catch_unwind().await else {
            return true;
        };
        self.note(&format!("{name}: {}", panicked_with(&*why)));
        false
    }

    /// One part, after which the VM is as before it, whatever came of it.
    async fn part(&self, name: &str, work: impl Future<Output = ()>) {
        println!("[check] == {name}");
        self.tried(name, work).await;
        let after = format!("after {name}");
        self.tried(&after, async { self.device_is_well() }).await;
        // Fails if it isn't frozen.
        let thaw = async { drop(app("fsfreeze --unfreeze /data").await) };
        self.tried(&after, thaw).await;
        self.tried(&after, app_does("touch /tmp/still")).await;
        self.is_well_again(&self.by_signals, &after).await;
    }

    fn device_is_well(&self) {
        let slow = self.slow();
        slow.goes_on();
        slow.delay(0);
    }

    async fn is_well_again(&self, vms: &Vms, after: &str) {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let o = asked(vms, after).await;
            if o.verdict == Verdict::Well {
                return;
            }
            if Instant::now() >= until {
                return self.expect(after, &o, false, "well");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// The VM's CPU for a while, during which it is asked `number` as a check asks, or nothing. What fails
    /// here is noted, and the part goes on to its verdict.
    async fn cpu(&self, when: &str, number: Option<u64>) {
        let name = format!("cpu, {when}");
        self.tried(&name, self.cpu_for(when, number)).await;
    }

    async fn cpu_for(&self, when: &str, number: Option<u64>) {
        let vms = &self.by_signals;
        let vm = vms.vm(ID).await.unwrap();
        let before = vms.signals(&vm).await.expect("signals");
        let until = Instant::now() + WATCHED;
        let mut silent = 0;
        while Instant::now() < until {
            if let Some(number) = number {
                let answer = vms.ask(&vm, number).await;
                silent += u32::from(answer == Answer::Silent);
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let after = vms.signals(&vm).await.expect("signals");
        println!(
            "[check] cpu, {when}: {}, silent {silent} times",
            cpu_said(&before, &after)
        );
        // One late answer is the host's load.
        assert!(silent <= 1, "silent {silent} times");
    }

    async fn look(&self) {
        if !self.tried("the boot", up()).await {
            return;
        }
        self.part("idle", self.idle()).await;
        self.part("spinning", self.spinning()).await;
        self.part("frozen", self.frozen()).await;
        self.part("frozen and spinning", self.frozen_and_spinning())
            .await;
        // For the rest: slow, then stopped, under a steady writer.
        let mut little = None;
        let begins = async {
            little = Some(TakesLittle::of(self));
            app_does(WRITER).await;
        };
        if self.tried("the writer", begins).await {
            for ms in [50, 500, SLOWEST] {
                self.part(&format!("{ms} ms a request"), self.slow_disk(ms))
                    .await;
            }
            self.part("the host's hang", self.hosts_hang()).await;
            let after = "after the host's hang, as served";
            self.is_well_again(&self.as_served, after).await;
        }
        let ends = async {
            app_does("touch /data/stop").await;
            app("ls -l /data").await;
        };
        self.tried("the end", ends).await;
        self.is_well_again(&self.by_signals, "after the writer")
            .await;
        drop(little);
    }

    /// And what the question alone costs its device.
    async fn idle(&self) {
        let vms = &*self.by_signals;
        app_does("sync").await;
        tokio::time::sleep(WRITTEN_BACK).await;
        self.cpu("idle and unasked", None).await;
        let vm = vms.vm(ID).await.unwrap();
        let before = vms.device(&vm).await.expect("the VM's device");
        let o = asked(vms, "idle").await;
        self.expect("idle", &o, o.verdict == Verdict::Well, "well");
        tokio::time::sleep(WRITTEN_BACK).await;
        let after = vms.device(&vm).await.unwrap();
        let cost = after.completed - before.completed;
        println!("[check] one question cost {cost} requests: {before:?} {after:?}");
        if !(1..=OWN_WRITES).contains(&cost) {
            self.note(&format!("one question cost {cost} requests"));
        }
        // Written once, then answered from memory.
        self.cpu("idle and asked", Some(1)).await;
    }

    /// Well: the guest's kernel gives the agent its turn beside whatever spins.
    async fn spinning(&self) {
        app_does(SPINNER).await;
        self.cpu("spinning and asked", Some(2)).await;
        let o = asked(&self.by_signals, "spinning").await;
        self.expect("spinning", &o, o.verdict == Verdict::Well, "well");
    }

    /// The guest hangs, the host has nothing to do.
    async fn frozen(&self) {
        // What was written before is on the device by then, or it would look slow.
        app_does("sync").await;
        tokio::time::sleep(WRITTEN_BACK).await;
        app_does("fsfreeze --freeze /data").await;
        let o = asked(&self.by_signals, "frozen").await;
        self.expect("frozen", &o, o.verdict == Verdict::Guest, "the guest");
        if !o.is_quiet {
            self.note(&format!("frozen: not quiet{}", signs(&o)));
        }
        let vms = self.by_signals.clone();
        let Some(path) = report::write(vms, ID.into(), self.incarnation, o).await else {
            return self.note("frozen: no report");
        };
        let report = std::fs::read_to_string(path).unwrap();
        println!("{}", &report[..report.len().min(4000)]);
    }

    /// Slow, though it is the guest that hangs: the host can't tell this from a guest that is short of CPU,
    /// or whose kernel works at what the write waits for. Such a hang is missed for as long as it spins.
    async fn frozen_and_spinning(&self) {
        app_does(SPINNER).await;
        app_does("fsfreeze --freeze /data").await;
        let o = asked(&self.by_signals, "frozen and spinning").await;
        let is_right = o.verdict == Verdict::Slow && !o.is_quiet;
        self.expect("frozen and spinning", &o, is_right, "slow");
    }

    /// The agent answers from memory all the while, so it isn't silent either. Nor can't it be told: the
    /// signals don't come from the slow disk, and one that doesn't tell shows nothing about the rules.
    async fn slow_disk(&self, ms: u32) {
        self.slow().delay(ms);
        // Until the host's cache takes no more the guest's writes are quick, and a "well" shows nothing.
        tokio::time::sleep(CACHE_FILLS).await;
        let (when, until) = (format!("{ms} ms a request"), Instant::now() + HANGS_FOR);
        let (mut asks, mut was_felt) = (0, false);
        while asks < 2 || (ms == SLOWEST && !was_felt && Instant::now() < until) {
            let o = asked(&self.by_signals, &when).await;
            asks += 1;
            was_felt |= o.took >= Duration::from_secs(1);
            let is_right = matches!(
                o.verdict,
                Verdict::Well | Verdict::Slow | Verdict::Host { own: false }
            );
            self.expect(&when, &o, is_right, "well, slow or the host");
        }
        if ms == SLOWEST && !was_felt {
            self.note(&format!(
                "{when}: no question took a second, so the guest never felt it"
            ));
        }
    }

    async fn hosts_hang(&self) {
        let vms = &*self.by_signals;
        self.slow().hangs();
        // Until the host's cache takes no more: up to then its device still completes what the guest writes.
        tokio::time::sleep(CACHE_FILLS).await;
        let until = Instant::now() + HANGS_FOR;
        while Instant::now() < until {
            let (a, b) = tokio::join!(
                asked(vms, "stopped, by its signals"),
                asked(&self.as_served, "stopped, as served")
            );
            let host = |own| Verdict::Host { own };
            self.expect(
                "stopped, by its signals",
                &a,
                a.verdict == host(false),
                "the host",
            );
            self.expect(
                "stopped, as served",
                &b,
                b.verdict == host(true),
                "the host's own",
            );
            let own = self.as_served.own_disk(tokio::time::Instant::now());
            if !matches!(own, OwnDisk::Waits(w) if w >= HANG) {
                self.note(&format!("the host's own write: {own:?}"));
            }
            // A wrong verdict may come at once.
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// A copy of a well guest counts. One that hangs while it is on the copy's device still comes back, by
    /// the second step if it `gets_steps`, and isn't moved again.
    async fn copied(&self, gets_steps: bool) {
        let c = DiskCopier::of(&self.platform).await.unwrap();
        let (fc, img, checks) = {
            let plat = self.platform.lock().await;
            let disks = plat.data_disk.copies_of(ID).unwrap();
            let fc = plat.vms[ID].process().unwrap();
            (fc, disks.img(ID), plat.disk_checks.clone())
        };
        let is_on_a_loop = || loop_open_by(fc.pid, &img).unwrap().is_some();
        for hangs in [false, true] {
            let f = c.freeze(ID).await.unwrap();
            assert!(!is_on_a_loop());
            f.hold.guest_was_well().await.unwrap();
            if hangs {
                app_does("fsfreeze --freeze /data").await;
            }
            if hangs && gets_steps {
                // Its reader is still at it.
                self.comes_off_the_copy(&checks).await;
                assert!(is_on_a_loop());
                let counts = f.hold.still_exact().await.is_ok();
                assert!(!counts, "its copy counts");
            }
            drop((f.image, f.view));
            f.hold.end().await.unwrap();
            assert!(is_on_a_loop(), "it stays in between");
        }
        let until = Instant::now() + Duration::from_secs(120);
        while checks.moves.may_move(&fc).is_ok() {
            assert!(Instant::now() < until, "nobody saw it hang");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        app_does("fsfreeze --unfreeze /data").await;
        self.is_well_again(&self.by_signals, "the thaw after a copy")
            .await;
        let Err(NotFrozen::Refused(Refused::Hung)) = c.freeze(ID).await else {
            panic!("moved again, or a failure");
        };
        assert!(is_on_a_loop());
    }

    /// A copy whose part was cut off comes to its end by itself. The VM isn't stopped in the middle of that.
    async fn copies_are_over(&self) {
        let copies = {
            let plat = self.platform.lock().await;
            plat.data_disk.copies_of(ID).unwrap().clone()
        };
        let until = Instant::now() + COPY_ENDS;
        loop {
            let copies = copies.clone();
            let is_clear = tokio::task::spawn_blocking(move || copies.is_clear(ID)).await;
            if is_clear.unwrap().unwrap() {
                return;
            }
            assert!(Instant::now() < until, "something is left of one");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

//! The moves of a jailed VM whose disk is on a slow device: a filesystem of the test's own, over a loop
//! and a dm-delay device. Nobody else's I/O passes through it.

use super::*;
use crate::disk_moves::onbox::rounds;
use std::cell::Cell;
use std::sync::Mutex as StdMutex;

/// What is added to each request, in ms. The last ones are far past a pause's budget.
const DELAYS: [u32; 6] = [0, 10, 50, 200, 1000, 3000];
const ROUNDS: usize = 4;
/// How far the guest's clock and ours may be apart, and its tick.
const JUST: Duration = Duration::from_millis(30);

pub(crate) struct Slow {
    name: String,
    file: PathBuf,
    on: PathBuf,
    lo: String,
    sectors: String,
    delay: Cell<u32>,
}

/// What it said, if it failed.
fn works(cmd: &str) -> Result<(), String> {
    let said = sh(&format!("({cmd}) && echo it-worked"));
    match said.lines().any(|l| l == "it-worked") {
        true => Ok(()),
        false => Err(format!("{cmd}: {said}")),
    }
}

impl Slow {
    /// A filesystem at `on`. Its writers wait for the device as soon as little is unwritten, as those of
    /// a busy host do, and not only once a share of the host's memory is.
    pub(crate) fn mount(on: &Path) -> Self {
        let file = on.with_extension("slow");
        let tag = on.file_name().unwrap().to_str().unwrap();
        let name = format!("{tag}-slow");
        let made = sh(&format!(
            "truncate -s 2G {0} && losetup -f --show {0}",
            file.display()
        ));
        let lo = made.trim().to_string();
        assert!(lo.starts_with("/dev/loop"), "{lo}");
        let sectors = sh(&format!("blockdev --getsz {lo}")).trim().to_string();
        let slow = Self {
            name,
            file,
            on: on.into(),
            lo,
            sectors,
            delay: Cell::new(0),
        };
        let (name, table) = (&slow.name, slow.table(0));
        let made = sh(&format!(
            "dmsetup create {name} --table '{table}' && mkfs.ext4 -q /dev/mapper/{name} && mount /dev/mapper/{name} {} &&
             b=/sys/block/$(basename $(readlink -f /dev/mapper/{name}))/bdi &&
             echo 1 > $b/strict_limit && echo 16777216 > $b/max_bytes && echo made",
            slow.on.display()
        ));
        assert!(made.trim().ends_with("made"), "{made}");
        slow
    }

    fn table(&self, ms: u32) -> String {
        format!("0 {} delay {} 0 {ms}", self.sectors, self.lo)
    }

    pub(crate) fn delay(&self, ms: u32) {
        self.set_delay(ms).unwrap();
        self.delay.set(ms);
    }

    fn set_delay(&self, ms: u32) -> Result<(), String> {
        let (name, table) = (&self.name, self.table(ms));
        works(&format!(
            "dmsetup reload {name} --table '{table}' && dmsetup suspend --nolockfs {name} && dmsetup resume {name}"
        ))
    }

    /// Requests are taken and kept, until [`Self::goes_on`].
    pub(crate) fn hangs(&self) {
        let name = &self.name;
        works(&format!("dmsetup suspend --nolockfs --noflush {name}")).unwrap();
    }

    pub(crate) fn goes_on(&self) {
        works(&format!("dmsetup resume {}", self.name)).unwrap();
    }
}

/// Every step is tried whatever became of the ones before. One that fails fails the test: a device left on
/// the machine is in the way of all others.
impl Drop for Slow {
    fn drop(&mut self) {
        let mut failed = vec![];
        if self.delay.get() != 0 {
            failed.extend(self.set_delay(0).err());
        }
        let (name, lo, on) = (&self.name, &self.lo, self.on.display());
        // Whoever looks at a new loop, as udev does, has its file open for a moment.
        let unmount = format!(
            "for n in 1 2 3 4 5; do umount {on} && exit; sleep 1; done; umount -l {on}; exit 1"
        );
        for step in [
            unmount,
            format!("dmsetup remove --retry {name}"),
            format!("losetup -d {lo}"),
        ] {
            failed.extend(works(&step).err());
        }
        eprint!(
            "{}",
            sh(&format!("rm -f {}; rmdir {on}", self.file.display()))
        );
        if failed.is_empty() {
            return;
        }
        // A second panic would end the process, and the clean-up of others with it.
        if std::thread::panicking() {
            eprintln!("not cleaned up: {failed:?}");
        } else {
            panic!("not cleaned up: {failed:?}");
        }
    }
}

/// The guest's own clock, beside ours: it says how long it stood still, whatever Firecracker answered.
struct Clock<'a> {
    log: &'a Path,
    /// Our time at the guest's zero, or later by how long the line took. The least of all is the best.
    zero: Option<Instant>,
}

impl Clock<'_> {
    /// Wait for its next line. Only while the disk is quick: the log may be on it.
    fn look(&mut self) {
        let last = || {
            let log = self.said();
            let mut said = log.lines().rev();
            said.find_map(|l| hundredths(l.trim().strip_prefix("GUEST time ")?))
        };
        let (before, until) = (last(), Instant::now() + SOON);
        while last() == before {
            assert!(Instant::now() < until, "the guest's clock is silent");
            std::thread::sleep(Duration::from_millis(1));
        }
        let zero = Instant::now().checked_sub(last().unwrap()).unwrap();
        self.zero = Some(self.zero.map_or(zero, |z| z.min(zero)));
    }

    /// What the guest said, but for a line it is still at: that comes a byte at a time, and its number
    /// would be another.
    fn said(&self) -> String {
        let log = std::fs::read(self.log).unwrap();
        let whole = log.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
        String::from_utf8_lossy(&log[..whole]).into_owned()
    }

    /// Each time that it stood still for 50 ms or more, by our clock.
    fn stood_still(&self) -> Vec<(Instant, Instant)> {
        let zero = self.zero.unwrap();
        let log = self.said();
        let still = log.lines().filter_map(|l| {
            let (from, to) = l.trim().strip_prefix("GUEST still ")?.split_once(' ')?;
            Some((zero + hundredths(from)?, zero + hundredths(to)?))
        });
        still.collect()
    }
}

/// When the VM's only CPU waited for a disk itself, as Firecracker's thread for it. That is the guest's console:
/// a file on the slow disk, written on that thread, which then waits for the file system's journal or for its
/// unwritten pages. A paused CPU waits for a message, and so never like this.
struct Waits(Arc<StdMutex<Vec<(Instant, Instant)>>>);

impl Waits {
    /// Looks until the VM is gone.
    fn of(pid: u32) -> Self {
        // Between two looks further apart nobody knows.
        const NEAR: Duration = Duration::from_millis(20);
        let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).unwrap();
        let mut tasks = tasks.map(|t| t.unwrap().path());
        let is_cpu = |t: &PathBuf| {
            let name = std::fs::read_to_string(t.join("comm")).unwrap();
            name.starts_with("fc_vcpu")
        };
        let stat = tasks.find(is_cpu).expect("the CPU's thread").join("stat");
        let waits = Arc::new(StdMutex::new(Vec::<(Instant, Instant)>::new()));
        let seen = waits.clone();
        std::thread::spawn(move || {
            let mut last = None;
            while let Ok(stat) = std::fs::read_to_string(&stat) {
                let now = Instant::now();
                let state = stat.rsplit_once(')').unwrap().1.trim_start();
                let is_waiting = state.starts_with('D');
                if is_waiting && let Some(last) = last.filter(|l| now - *l < NEAR) {
                    let mut seen = seen.lock().unwrap();
                    match seen.last_mut() {
                        Some(w) if w.1 == last => w.1 = now,
                        _ => seen.push((last, now)),
                    }
                }
                last = is_waiting.then_some(now);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        Self(waits)
    }

    /// How long of the time from `from` to `to`.
    fn within(&self, from: Instant, to: Instant) -> Duration {
        let waits = self.0.lock().unwrap();
        let both = |w: &(Instant, Instant)| w.1.min(to).saturating_duration_since(w.0.max(from));
        waits.iter().map(both).sum()
    }
}

/// `12.34`, or `1234`: a line that another wrote into is none.
fn hundredths(said: &str) -> Option<Duration> {
    let n: u64 = said.replace('.', "").parse().ok()?;
    Some(Duration::from_millis(n * 10))
}

/// Decides whether a mail VM may be copied on a host whose disks are slow or busy: at any speed a pause
/// ends at its budget, a move that can't be made in it leaves the VM running where it is, without a
/// snapshot that fills, and once the disk is quick again the VM is back on a loop with all it wrote.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn a_jailed_vm_on_a_slow_disk_never_stands_still_for_long() {
    let mut slow = None;
    let Some(mut j) = Jailed::asleep_on("w", |dir| slow = Some(Slow::mount(dir))) else {
        return;
    };
    // Not moved: it goes after the VM that is on it.
    let slow = slow.as_ref().unwrap();
    j.make_hard();
    j.start(None);
    wait_for(&j.log, 45);
    let budget = pause::BUDGET + Duration::from_millis(50);
    let mut clock = Clock {
        log: &j.log,
        zero: None,
    };
    let waits = Waits::of(j.pid);
    // It tells of a pause, and that is no wait for a disk, or its silence later says nothing.
    clock.look();
    let api = j.platform().blocking_lock().vms[&j.id].api();
    let begun = Instant::now();
    pause::paused(&api, Duration::from_secs(5), |_| {
        std::thread::sleep(Duration::from_millis(400));
        Ok(())
    })
    .unwrap();
    let ended = Instant::now();
    clock.look();
    clock.look();
    let told = clock.stood_still();
    let known = told.iter().find(|s| s.0 < ended && s.1 > begun);
    let known = known.map(|s| (s.1 - s.0 - waits.within(s.0, s.1)).as_millis());
    assert!(
        known.is_some_and(|ms| (390..600).contains(&ms)),
        "{known:?} of 400 ms: {told:?}"
    );
    // When each pause began, and how long each disk was how slow.
    let (mut paused, mut slow_times) = (vec![], vec![]);
    // The part of the latter before any move.
    let mut unmoved = vec![];
    for ms in DELAYS {
        let (mut there_ms, mut back_ms) = (vec![], vec![]);
        // Moves that weren't begun, and those cut off.
        let (mut refused, mut cut) = (0, 0);
        let mut seen = |m: &Moved, moved: &mut Vec<f64>| {
            assert_ne!(m.on, On::Lost, "{ms}: {m:?}");
            match (m.pause, &m.error) {
                (None, _) => refused += 1,
                (Some(p), _) if p > budget => panic!("{ms}: {m:?}"),
                (Some(_), None) => moved.push(super::ms(m)),
                (Some(_), Some(_)) => cut += 1,
            }
            if let Some(e) = &m.error {
                eprintln!("[jailed] {ms} ms: {e:#}");
            }
        };
        for _ in 0..rounds(ROUNDS) {
            slow.delay(0);
            clock.look();
            let trip = Trip::prepare(&j.rt, j.platform(), &j.id);
            let d = trip.build();
            slow.delay(ms);
            // For what is unwritten to pile up, and to see how the guest stands still for the disk alone.
            let begun = Instant::now();
            std::thread::sleep(Duration::from_secs(2));
            unmoved.push((ms, begun, Instant::now()));
            let at = Cell::new(None);
            let note = |s| {
                if s == Step::Paused {
                    at.set(Some(Instant::now()));
                }
            };
            let m = trip.there(&d, &note);
            paused.extend(at.take().map(|at| (ms, at, m.pause)));
            seen(&m, &mut there_ms);
            if m.on == On::New {
                d.drop_frozen().unwrap();
                assert_eq!(trip.copies.place().with_area().unwrap(), None, "{ms}");
                for _ in 0..3 {
                    let m = trip.back(&d, &note);
                    paused.extend(at.take().map(|at| (ms, at, m.pause)));
                    seen(&m, &mut back_ms);
                    if m.on == On::New {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            drop(d);
            slow_times.push((ms, begun, Instant::now()));
            slow.delay(0);
            trip.sweep_clear();
            j.assert_right("quick again");
            wait_for(&j.log, confirmed(&j.log) + 3);
        }
        eprintln!("[jailed] {ms} ms a request: not begun {refused}, cut off {cut}");
        for (way, moved) in [("there", there_ms), ("back", back_ms)] {
            if !moved.is_empty() {
                worst(&format!("jailed, {ms} ms a request, {way}"), moved);
            }
        }
    }
    clock.look();
    clock.look();
    let still = clock.stood_still();
    let ms_of = |s: &(Instant, Instant)| (s.1 - s.0).as_millis();
    for delay in DELAYS {
        // The longest that its CPU waited for a disk in one standstill with no move near. A move may make it
        // wait too, by what it writes down: so no more than this is taken for the disk's.
        let alone = unmoved.iter().filter(|u| u.0 == delay).flat_map(|u| {
            let part = |s: &(Instant, Instant)| waits.within(s.0.max(u.1), s.1.min(u.2));
            still.iter().map(part)
        });
        let alone = alone.max().unwrap_or_default().as_millis();
        eprintln!("[jailed] {delay} ms: before a move it waited {alone} ms for a disk at worst");
        // A pause's own: from when Firecracker says that the VM stands still, and without what its CPU
        // waited for a disk, up to that.
        for (_, at, pause) in paused.iter().filter(|p| p.0 == delay) {
            let around = still
                .iter()
                .find(|s| s.0 <= *at + JUST && s.1 + JUST >= *at);
            let (all, after, waited) = around.map_or((0, 0, 0), |s| {
                let after = s.1.saturating_duration_since(*at).as_millis();
                (ms_of(s), after, waits.within(*at, s.1).as_millis())
            });
            eprintln!(
                "[jailed] {delay} ms: a pause of {pause:?}: the guest stood still {all} ms, {after} from the pause on, {waited} of them for a disk"
            );
            assert!(
                after - waited.min(alone).min(after) < budget.as_millis() + 100,
                "{delay}: the guest stood still {after} ms, {waited} of them for a disk, {alone} without a move"
            );
        }
        let none = |s: &&(Instant, Instant)| {
            !paused
                .iter()
                .any(|p| s.0 <= p.1 + JUST && s.1 + JUST >= p.1)
        };
        let within = |s: &&(Instant, Instant)| {
            slow_times
                .iter()
                .any(|t| t.0 == delay && s.0 > t.1 && s.1 < t.2)
        };
        let own: Vec<_> = still
            .iter()
            .filter(none)
            .filter(within)
            .map(|s| (ms_of(s), waits.within(s.0, s.1).as_millis()))
            .collect();
        let worst = own.iter().max();
        eprintln!(
            "[jailed] {delay} ms: without a pause it stood still {} times, worst {worst:?} (ms, of them for a disk)",
            own.len()
        );
    }
    j.reopen_in_the_jail();
    j.end_and_check();
}

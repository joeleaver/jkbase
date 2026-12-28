//! The moves of a jailed VM whose disk is on a slow device: a filesystem of the test's own, over a loop
//! and a dm-delay device. Nobody else's I/O passes through it.

use super::*;
use std::cell::Cell;

/// What is added to each request, in ms. The last ones are far past a pause's budget.
const DELAYS: [u32; 6] = [0, 10, 50, 200, 1000, 3000];
const ROUNDS: usize = 4;

struct Slow {
    name: String,
    file: PathBuf,
    on: PathBuf,
    lo: String,
    sectors: String,
    delay: Cell<u32>,
}

impl Slow {
    /// A filesystem at `on`. Its writers wait for the device as soon as little is unwritten, as those of
    /// a busy host do, and not only once a share of the host's memory is.
    fn mount(on: &Path) -> Self {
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

    fn delay(&self, ms: u32) {
        let (name, table) = (&self.name, self.table(ms));
        let set = sh(&format!(
            "dmsetup reload {name} --table '{table}' && dmsetup suspend --nolockfs {name} && dmsetup resume {name} && echo set"
        ));
        assert!(set.contains("set"), "{set}");
        self.delay.set(ms);
    }
}

impl Drop for Slow {
    fn drop(&mut self) {
        if self.delay.get() != 0 && !std::thread::panicking() {
            self.delay(0);
        }
        let (name, lo) = (&self.name, &self.lo);
        eprint!(
            "{}",
            sh(&format!(
                "umount {0} || umount -l {0}; dmsetup remove --retry {name}; losetup -d {lo}; rm -f {1}; rmdir {0}",
                self.on.display(),
                self.file.display()
            ))
        );
    }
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
    // The guest then has as many writers and readers as fill its queue.
    let hard = format!("debugfs -w -R 'write /dev/null hard' {}", j.img.display());
    eprint!("{}", sh(&hard));
    j.start(None);
    wait_for(&j.log, 45);
    let budget = pause::BUDGET + Duration::from_millis(50);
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
        for _ in 0..ROUNDS {
            slow.delay(0);
            let trip = Trip::prepare(&j.rt, j.platform(), &j.id);
            let d = trip.build();
            slow.delay(ms);
            // For what is unwritten to pile up.
            std::thread::sleep(Duration::from_millis(500));
            let m = trip.there(&d, &|_| {});
            seen(&m, &mut there_ms);
            if m.on == On::New {
                d.drop_frozen().unwrap();
                assert_eq!(trip.copies.place().with_area().unwrap(), None, "{ms}");
                for _ in 0..3 {
                    let m = trip.back(&d, &|_| {});
                    seen(&m, &mut back_ms);
                    if m.on == On::New {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            drop(d);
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
    j.reopen_in_the_jail();
    j.end_and_check();
}

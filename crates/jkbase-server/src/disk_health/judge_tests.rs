use super::*;

const SEC: Duration = Duration::from_secs(1);

pub(in crate::disk_health) fn device() -> DeviceIo {
    DeviceIo {
        number: "7:3".into(),
        on_copy: false,
        completed: 100,
        writes: 60,
        open: 0,
        is_suspended: false,
    }
}

/// Of a host with nothing to do for the VM.
pub(in crate::disk_health) fn still(at: Instant) -> Signals {
    Signals {
        at,
        device: Some(device()),
        cpu: Some(CpuTime {
            used: 5_000_000,
            waited: 1_000_000,
        }),
        firecracker_answers: true,
        waits_for_disk: false,
    }
}

/// A look every five seconds until the 35th, each with signals.
fn looks(answer: Answer, with: impl Fn(u32, &mut Signals)) -> Vec<Look> {
    let begun = Instant::now();
    (0..8)
        .map(|n| {
            let at = begun + SEC * 5 * n;
            let mut signals = still(at);
            with(n, &mut signals);
            Look {
                at,
                answer: answer.clone(),
                signals: Some(signals),
            }
        })
        .collect()
}

fn at_35(looks: &[Look]) -> Option<Verdict> {
    judge(looks, &OwnDisk::Answers, SEC * 35)
}

fn dev(s: &mut Signals) -> &mut DeviceIo {
    s.device.as_mut().unwrap()
}

fn cpu(s: &mut Signals) -> &mut CpuTime {
    s.cpu.as_mut().unwrap()
}

fn quiet(looks: &[Look]) -> bool {
    is_quiet(&looks.iter().flat_map(|l| &l.signals).collect::<Vec<_>>())
}

const UNCLEAR: Verdict = Verdict::CantTell(Why::Unclear);
const HOST: Verdict = Verdict::Host { own: false };

#[test]
fn an_end_is_told_at_once() {
    let ends = [
        (Answer::Done, Verdict::Well),
        (Answer::Failed("x".into()), Verdict::Failed("x".into())),
        (Answer::NoDisk, Verdict::CantTell(Why::NoDisk)),
        (Answer::Odd, Verdict::CantTell(Why::Odd)),
        (
            Answer::Untried("x".into()),
            Verdict::CantTell(Why::Untried("x".into())),
        ),
    ];
    for (answer, verdict) in ends {
        let mut l = looks(Answer::Open, |_, _| {});
        l.last_mut().unwrap().answer = answer;
        for own in [OwnDisk::NotAsked, OwnDisk::Waits(HANG)] {
            assert_eq!(judge(&l, &own, SEC), Some(verdict.clone()));
        }
    }
    assert_eq!(judge(&[], &OwnDisk::Answers, LONGEST), None);
}

#[test]
fn nothing_moves_for_thirty_seconds_and_it_is_the_guest() {
    let l = looks(Answer::Open, |_, _| {});
    assert_eq!(at_35(&l), Some(Verdict::Guest));
    assert_eq!(judge(&l, &OwnDisk::Answers, HANG), Some(Verdict::Guest));
    let before = HANG - Duration::from_millis(1);
    assert_eq!(judge(&l, &OwnDisk::Answers, before), None);
}

#[test]
fn whatever_moves_is_slow() {
    let cases: [fn(u32, &mut Signals); 3] = [
        |n, s| dev(s).completed += 2 * u64::from(n),
        // 52% of a CPU in one of the pauses.
        |n, s| cpu(s).used += if n > 3 { 2_600_000 } else { 0 },
        // One request at a time, for seconds each.
        |n, s| {
            dev(s).open = 1;
            dev(s).completed += u64::from(n / 4);
        },
    ];
    for case in cases {
        assert_eq!(at_35(&looks(Answer::Open, case)), Some(Verdict::Slow));
    }
}

/// The agent's own block reaches the device late, and may be all it completes.
#[test]
fn the_checks_own_write_is_no_movement() {
    let late = |of| move |n, s: &mut Signals| dev(s).completed += if n > 5 { of } else { 0 };
    let l = looks(Answer::Open, late(OWN_WRITES));
    assert_eq!(at_35(&l), Some(Verdict::Guest));
    let l = looks(Answer::Open, late(OWN_WRITES + 1));
    assert_eq!(at_35(&l), Some(Verdict::Slow));
    // An idle guest's CPU.
    let l = looks(Answer::Open, |n, s| cpu(s).used += u64::from(n) * 49_000);
    assert_eq!(at_35(&l), Some(Verdict::Guest));
}

/// As seen in a real VM whose disk its own guest froze, else idle, on a host at load 25: 1.5 to 2.4% of a
/// CPU. What it waited for wasn't looked at yet.
#[test]
fn an_idle_vm_whose_disk_is_frozen_is_the_guest() {
    let seen = [
        (0, 1_476_093),
        (5_015, 1_562_256),
        (10_029, 1_634_821),
        (15_518, 1_758_309),
        (20_543, 1_876_890),
        (25_558, 1_964_221),
    ];
    let mut l = looks(Answer::Open, |_, _| {});
    l.truncate(seen.len());
    let begun = l[0].at;
    for (look, (ms, used)) in l.iter_mut().zip(seen) {
        look.at = begun + Duration::from_millis(ms);
        let s = look.signals.as_mut().unwrap();
        (s.at, cpu(s).used) = (look.at, used);
    }
    let asked = Duration::from_millis(31_588);
    let verdict = judge(&l, &OwnDisk::Answers, asked);
    assert_eq!(verdict, Some(Verdict::Guest));
    assert!(quiet(&l));
}

/// Its own write may not have had its turn. Nor may that of a VM that the host lets wait, however little it
/// used then.
#[test]
fn a_guest_that_spins_or_waits_for_a_cpu_is_slow() {
    // In ms a second.
    for (used, waited, verdict) in [
        (1000, 0, Verdict::Slow),
        (3900, 100, Verdict::Slow),
        (100, 900, Verdict::Slow),
        (20, 500, Verdict::Slow),
        // An app that serves from memory, and an idle VM on a busy host.
        (400, 50, Verdict::Guest),
        (20, 200, Verdict::Guest),
    ] {
        let l = looks(Answer::Open, |n, s| {
            cpu(s).used += u64::from(n) * 5_000 * used;
            cpu(s).waited += u64::from(n) * 5_000 * waited;
        });
        assert_eq!(at_35(&l), Some(verdict), "{used} {waited}");
        assert_eq!(quiet(&l), (used, waited) == (20, 200));
    }
}

/// A VM that waits for a CPU all the time, on a host so short of it that all but two looks came to nothing:
/// the kernel had counted 2 s of the 5 between them.
#[test]
fn two_looks_close_together_are_no_hang() {
    let mut l = looks(Answer::Open, |n, s| {
        cpu(s).waited += if n == 7 { 2_000_000 } else { 0 };
    });
    l[..6].iter_mut().for_each(|l| l.signals = None);
    assert_eq!(at_35(&l), None);
    assert_eq!(judge(&l, &OwnDisk::Answers, LONGEST), Some(UNCLEAR));
    assert!(!quiet(&l));
}

#[test]
fn what_the_host_keeps_is_the_hosts() {
    let cases: [fn(u32, &mut Signals); 4] = [
        |n, s| s.firecracker_answers = n != 4,
        |n, s| s.waits_for_disk = n == 4,
        |_, s| dev(s).open = 3,
        |_, s| dev(s).is_suspended = true,
    ];
    for case in cases {
        for answer in [Answer::Open, Answer::Silent] {
            assert_eq!(at_35(&looks(answer, case)), Some(HOST));
        }
    }
}

#[test]
fn an_agent_that_says_nothing_is_silent_whether_or_not_it_moves() {
    let l = looks(Answer::Silent, |_, _| {});
    assert_eq!(at_35(&l), Some(Verdict::Silent));
    let spins = |n: u32, s: &mut Signals| cpu(s).used += u64::from(n) * 5_000_000;
    let l = looks(Answer::Silent, spins);
    assert_eq!(at_35(&l), Some(Verdict::Silent));
    // One answer in the last thirty seconds, and it isn't.
    let mut l = looks(Answer::Silent, |_, _| {});
    l[3].answer = Answer::Open;
    assert_eq!(at_35(&l), None);
    assert_eq!(judge(&l, &OwnDisk::Answers, LONGEST), Some(UNCLEAR));
}

#[test]
fn the_hosts_own_disk_goes_first() {
    let l = looks(Answer::Open, |_, _| {});
    let own = |own, asked| judge(&l, &own, asked);
    let host = Some(Verdict::Host { own: true });
    assert_eq!(own(OwnDisk::Waits(HANG), SEC * 3), host);
    assert_eq!(own(OwnDisk::Waits(HANG), SEC * 35), host);
    for waits in [OwnDisk::NotAsked, OwnDisk::Waits(HANG - SEC)] {
        assert_eq!(own(waits.clone(), SEC * 35), None);
        assert_eq!(own(waits, LONGEST), Some(UNCLEAR));
    }
    assert_eq!(own(OwnDisk::Fails, SEC * 35), Some(UNCLEAR));
}

#[test]
fn what_is_missing_or_doesnt_fit_is_never_a_hang() {
    let cases: [fn(u32, &mut Signals); 7] = [
        |_, s| s.device = None,
        |n, s| s.device = s.device.take().filter(|_| n != 3),
        |_, s| s.cpu = None,
        // Counted anew: another device, or another process.
        |n, s| dev(s).completed -= u64::from(n),
        |n, s| cpu(s).used -= u64::from(n),
        |n, s| cpu(s).waited -= u64::from(n),
        |n, s| dev(s).number = format!("7:{}", n / 7),
    ];
    for case in cases {
        for answer in [Answer::Open, Answer::Silent] {
            let l = looks(answer, case);
            assert_eq!(at_35(&l), None);
            assert_eq!(judge(&l, &OwnDisk::Answers, LONGEST), Some(UNCLEAR));
        }
    }
    let mut l = looks(Answer::Open, |_, _| {});
    l.iter_mut().skip(1).for_each(|l| l.signals = None);
    assert_eq!(at_35(&l), None);
    l[0].signals = None;
    assert_eq!(judge(&l, &OwnDisk::Answers, LONGEST), Some(UNCLEAR));
}

#[test]
fn the_strict_rule_wants_all_quiet_at_every_look() {
    let quiet = |with: fn(u32, &mut Signals)| quiet(&looks(Answer::Open, with));
    assert!(quiet(|_, _| {}));
    let not: [fn(u32, &mut Signals); 6] = [
        |n, s| dev(s).open = u64::from(n == 2),
        |n, s| dev(s).completed += 2 * u64::from(n),
        // 12% of a CPU in one of the pauses.
        |n, s| cpu(s).used += if n > 3 { 600_000 } else { 0 },
        |n, s| s.firecracker_answers = n != 2,
        |n, s| s.waits_for_disk = n == 2,
        |_, s| s.device = None,
    ];
    for with in not {
        assert!(!quiet(with));
    }
    assert!(!is_quiet(&[]));
}

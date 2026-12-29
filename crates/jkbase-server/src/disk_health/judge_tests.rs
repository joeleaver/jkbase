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
        cpu_usec: Some(5_000_000),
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
        // 2% of a CPU in one of the pauses.
        |n, s| *s.cpu_usec.as_mut().unwrap() += if n > 3 { 100_000 } else { 0 },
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
    let l = looks(Answer::Open, |n, s| {
        *s.cpu_usec.as_mut().unwrap() += u64::from(n) * 49_000
    });
    assert_eq!(at_35(&l), Some(Verdict::Guest));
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
    let spins = |n: u32, s: &mut Signals| *s.cpu_usec.as_mut().unwrap() += u64::from(n) * 5_000_000;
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
    let cases: [fn(u32, &mut Signals); 6] = [
        |_, s| s.device = None,
        |n, s| s.device = s.device.take().filter(|_| n != 3),
        |_, s| s.cpu_usec = None,
        // Counted anew: another device, or another process.
        |n, s| dev(s).completed -= u64::from(n),
        |n, s| *s.cpu_usec.as_mut().unwrap() -= u64::from(n),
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
    let quiet = |with: fn(u32, &mut Signals)| {
        let l = looks(Answer::Open, with);
        is_quiet(
            &l.iter()
                .map(|l| l.signals.as_ref().unwrap())
                .collect::<Vec<_>>(),
        )
    };
    assert!(quiet(|_, _| {}));
    let not: [fn(u32, &mut Signals); 6] = [
        |n, s| dev(s).open = u64::from(n == 2),
        |n, s| dev(s).completed += 2 * u64::from(n),
        |n, s| *s.cpu_usec.as_mut().unwrap() += if n > 3 { 100_000 } else { 0 },
        |n, s| s.firecracker_answers = n != 2,
        |n, s| s.waits_for_disk = n == 2,
        |_, s| s.device = None,
    ];
    for with in not {
        assert!(!quiet(with));
    }
    assert!(!is_quiet(&[]));
}

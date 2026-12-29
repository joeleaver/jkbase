use super::super::judge::tests::{device, still};
use super::super::judge::{Answer, Look};
use super::*;

fn none(_: Duration) -> Duration {
    Duration::ZERO
}

/// A host whose VMs' checks end as they begin, with what the test says.
struct Days {
    r: Records,
    now: Instant,
    running: Vec<(String, u64)>,
}

impl Days {
    fn with(id: &str) -> Self {
        let mut d = Self {
            r: Records::new(),
            now: Instant::now(),
            running: vec![(id.into(), 1)],
        };
        assert!(d.due().is_empty());
        d.now += BOOT_GRACE;
        d
    }

    fn due(&mut self) -> Vec<(String, Before)> {
        self.r.due(&self.running, self.now, none)
    }

    /// The next check, whenever it is due.
    fn next(&mut self, o: &Outcome) -> Say {
        let began = self.now;
        loop {
            if let Some((id, _)) = self.due().first() {
                return self.r.note(id, o, self.now, none);
            }
            assert!(self.now - began < EVERY * 2, "never due");
            self.now += Duration::from_secs(5);
        }
    }

    /// Checks for `time`; what was said.
    fn for_(&mut self, time: Duration, o: &Outcome) -> Vec<Say> {
        let until = self.now + time;
        let mut said = vec![];
        while self.now < until {
            let say = self.next(o);
            said.extend((say != Say::default()).then_some(say));
        }
        said
    }
}

fn found(verdict: Verdict) -> Outcome {
    let now = Instant::now();
    let is_well = verdict == Verdict::Well;
    Outcome {
        verdict,
        took: Duration::from_millis(30),
        device: is_well.then(device),
        looks: vec![Look {
            at: now,
            answer: Answer::Open,
            signals: Some(still(now)),
        }],
        is_quiet: true,
    }
}

fn line(kind: Kind) -> Say {
    Say {
        line: Some(Some(kind)),
        ..Say::default()
    }
}

fn again() -> Say {
    Say {
        line: Some(None),
        ..Say::default()
    }
}

#[test]
fn a_vm_is_asked_after_its_start_and_then_every_five_minutes() {
    let mut r = Records::new();
    let (running, now) = (vec![("shop".to_string(), 1)], Instant::now());
    // As far off as chance has it.
    let all = |most| most;
    assert!(r.due(&running, now, all).is_empty());
    let first = now + BOOT_GRACE + EVERY;
    assert!(
        r.due(&running, first - Duration::from_secs(1), all)
            .is_empty()
    );
    assert_eq!(r.due(&running, first, all).len(), 1);
    // Never a second time while the first goes on, however long.
    assert!(r.due(&running, first + HOUR, all).is_empty());
    r.note("shop", &found(Verdict::Well), first, none);
    let next = first + EVERY - EVERY / 10;
    assert!(
        r.due(&running, next - Duration::from_secs(1), all)
            .is_empty()
    );
    assert_eq!(r.due(&running, next, all).len(), 1);
    // Its asker is lost.
    r.given_up("shop", next);
    assert_eq!(r.due(&running, next + EVERY, all).len(), 1);
}

#[test]
fn a_vm_that_boots_anew_is_a_new_one_but_not_a_second() {
    let mut d = Days::with("shop");
    assert_eq!(d.due().len(), 1);
    d.running = vec![("shop".into(), 2)];
    d.now += HOUR;
    assert!(d.due().is_empty(), "two askers");
    // Gone, it is still somebody's to ask until he is back.
    d.running.clear();
    assert!(d.due().is_empty());
    d.running = vec![("shop".into(), 3)];
    assert!(d.due().is_empty(), "two askers");
    d.r.note("shop", &found(Verdict::Guest), d.now, none);
    assert!(d.due().is_empty(), "no grace");
    d.now += BOOT_GRACE;
    let due = d.due();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].1, Before::default());
}

#[test]
fn a_busy_vm_is_asked_at_least_hourly() {
    let mut d = Days::with("shop");
    d.next(&found(Verdict::Well));
    let asked = d.now;
    let busy = Outcome {
        device: Some(device()),
        ..Outcome::of(Verdict::Busy)
    };
    loop {
        let due = d.due();
        if let Some((_, before)) = due.first() {
            if before.unless_busy.is_none() {
                break;
            }
            d.r.note("shop", &busy, d.now, none);
        }
        d.now += Duration::from_secs(5);
        assert!(d.now - asked < AT_LEAST * 2, "never asked");
    }
    let waited = d.now - asked;
    assert!(
        waited >= AT_LEAST && waited <= AT_LEAST + EVERY,
        "{waited:?}"
    );
}

#[test]
fn in_doubt_it_is_asked_again_soon_and_its_signals_are_kept() {
    for (verdict, soon) in [
        (Verdict::Slow, true),
        (Verdict::Guest, true),
        (Verdict::Silent, true),
        (Verdict::Host { own: false }, true),
        (Verdict::Host { own: true }, true),
        (Verdict::Well, false),
        (Verdict::CantTell(Why::Unclear), false),
    ] {
        let mut d = Days::with("shop");
        d.next(&found(verdict.clone()));
        d.now += IN_DOUBT;
        let due = d.due();
        assert_eq!(due.len() == 1, soon, "{verdict:?}");
        assert!(due.iter().all(|(_, b)| b.signals.is_some()));
    }
}

#[test]
fn a_line_for_each_change_and_none_for_what_is_well() {
    let mut d = Days::with("shop");
    let well = found(Verdict::Well);
    assert_eq!(d.for_(HOUR, &well), []);
    assert_eq!(d.for_(HOUR, &found(Verdict::CantTell(Why::Unclear))), []);
    let guest = Say {
        report: true,
        ..line(Kind::Guest)
    };
    assert_eq!(d.for_(HOUR, &found(Verdict::Guest)), [guest]);
    // Doubt takes nothing back.
    assert_eq!(d.for_(HOUR, &found(Verdict::CantTell(Why::Changes))), []);
    assert_eq!(d.next(&found(Verdict::Guest)), Say::default());
    assert_eq!(d.next(&found(Verdict::Silent)), line(Kind::Silent));
    assert_eq!(
        d.next(&found(Verdict::Host { own: false })),
        line(Kind::Host)
    );
    assert_eq!(d.for_(HOUR, &well), [again()]);
    // The host's own disk has its one alert elsewhere.
    assert_eq!(d.for_(HOUR, &found(Verdict::Host { own: true })), []);
    let full = found(Verdict::Failed("full".into()));
    assert_eq!(d.for_(HOUR, &full), [line(Kind::Failed)]);
    let taken = found(Verdict::CantTell(Why::Untried("taken".into())));
    assert_eq!(d.for_(HOUR, &taken), [line(Kind::Untried)]);
}

#[test]
fn slow_is_news_after_ten_minutes_on_end() {
    let mut d = Days::with("shop");
    let slow = found(Verdict::Slow);
    assert_eq!(d.for_(LASTS - IN_DOUBT, &slow), []);
    assert_eq!(d.next(&found(Verdict::Well)), Say::default());
    let began = d.now;
    assert_eq!(d.for_(HOUR, &slow), [line(Kind::Slow)]);
    assert!(d.now - began >= LASTS);
    assert_eq!(d.next(&found(Verdict::Well)), again());
}

#[test]
fn six_lines_an_hour_and_the_rest_is_counted() {
    let mut d = Days::with("shop");
    let (guest, silent) = (found(Verdict::Guest), found(Verdict::Silent));
    let mut said = vec![];
    for _ in 0..30 {
        said.push(d.next(&guest));
        said.push(d.next(&silent));
    }
    said.retain(|s| *s != Say::default());
    assert_eq!(said.len(), LINES as usize);
    // It never was well in between: one hang.
    assert_eq!(said.iter().filter(|s| s.report).count(), 1);
    // A restart buys no more, nor does a while of being gone.
    d.running = vec![];
    d.due();
    d.running = vec![("shop".into(), 2)];
    assert_eq!(d.next(&guest), Say::default());
    d.now += HOUR;
    let say = d.next(&guest);
    // Silence was the last thing said, so each of the hangs after it was news.
    assert!(say.report && say.unsaid == 28, "{say:?}");
    assert_eq!(d.r.day.unsaid, 28);
}

#[test]
fn what_was_kept_back_is_said_when_it_may_be() {
    let mut d = Days::with("shop");
    for _ in 0..3 {
        d.next(&found(Verdict::Guest));
        d.next(&found(Verdict::Silent));
    }
    let said = d.for_(HOUR * 2, &found(Verdict::Guest));
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].line, Some(Some(Kind::Guest)));
}

/// The limit keeps back that the first one is over.
#[test]
fn a_hang_after_an_end_that_wasnt_said_is_a_new_one() {
    let mut d = Days::with("shop");
    let (well, guest) = (found(Verdict::Well), found(Verdict::Guest));
    let silent = found(Verdict::Silent);
    // The same as the next one is the last that is said.
    for o in [&guest, &well, &guest, &well, &silent, &guest] {
        assert!(d.next(o).line.is_some());
    }
    assert_eq!(d.next(&well), Say::default());
    // Its line is kept back as well, and its report comes with it.
    assert_eq!(d.next(&guest), Say::default());
    let said = d.for_(HOUR, &guest);
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0].line, Some(Some(Kind::Guest)));
    assert!(said[0].report && said[0].unsaid >= 2, "{said:?}");
}

#[test]
fn the_strict_rule_is_counted_for_databases_alone() {
    let count = |id: &str, o: &Outcome| {
        let mut d = Days::with(id);
        let said = d.for_(HOUR, o);
        let told = said.iter().filter(|s| s.would_restart).count() as u64;
        assert_eq!(told, d.r.day.would_restart);
        told
    };
    for verdict in [Verdict::Guest, Verdict::Silent] {
        let mut o = found(verdict);
        assert_eq!(count("shop.db", &o), 1);
        assert_eq!(count("shop", &o), 0);
        assert_eq!(count("shop.mail", &o), 0);
        o.is_quiet = false;
        assert_eq!(count("shop.db", &o), 0);
    }
    for verdict in [Verdict::Slow, Verdict::Host { own: true }] {
        assert_eq!(count("shop.db", &found(verdict)), 0);
    }
    // Ten minutes on end: any other answer begins them anew.
    let mut d = Days::with("shop.db");
    for other in [Verdict::Slow, Verdict::CantTell(Why::Changes)] {
        d.for_(LASTS - IN_DOUBT * 2, &found(Verdict::Guest));
        d.next(&found(other));
    }
    d.for_(LASTS - IN_DOUBT * 2, &found(Verdict::Guest));
    assert_eq!(d.r.day.would_restart, 0);
    d.for_(LASTS, &found(Verdict::Guest));
    assert_eq!(d.r.day.would_restart, 1);
}

#[test]
fn the_vms_that_the_host_holds_up_are_counted() {
    let mut d = Days::with("shop");
    let held_up = found(Verdict::Host { own: false });
    for (o, n) in [
        (&found(Verdict::Guest), 0),
        (&held_up, 1),
        (&held_up, 1),
        (&found(Verdict::CantTell(Why::Changes)), 1),
        (&found(Verdict::Host { own: true }), 1),
        (&found(Verdict::Well), 0),
        (&held_up, 1),
    ] {
        d.next(o);
        assert_eq!(d.r.held_up(), n, "{:?}", o.verdict);
    }
    d.running.clear();
    d.due();
    assert_eq!(d.r.held_up(), 0);
}

/// The watchdog writes one about an app's.
#[test]
fn a_silence_has_a_report_unless_the_watchdog_writes_it() {
    let first = |id| Days::with(id).next(&found(Verdict::Silent)).report;
    assert!(first("shop.db") && first("shop.mail"));
    assert!(!first("shop"));
}

#[test]
fn one_hang_has_one_report_and_the_next_its_own() {
    let mut d = Days::with("shop.mail");
    let (guest, silent) = (found(Verdict::Guest), found(Verdict::Silent));
    let mut reports = |all: &[&Outcome]| all.iter().filter(|o| d.next(o).report).count();
    assert_eq!(reports(&[&silent, &guest, &silent, &silent]), 1);
    assert_eq!(reports(&[&found(Verdict::Well), &guest, &guest]), 1);
}

#[test]
fn a_report_that_failed_is_tried_again_but_not_for_ever() {
    let mut d = Days::with("shop");
    let guest = found(Verdict::Guest);
    let mut tries = 0;
    for _ in 0..20 {
        let say = d.next(&guest);
        assert_eq!(say.line.is_some(), tries == 0, "the hang is said once");
        if say.report {
            tries += 1;
            // Another VM's by this name.
            d.r.reported("shop", 2, None);
            assert!(!d.next(&guest).report);
            d.r.reported("shop", 1, None);
        }
    }
    assert_eq!(tries, REPORT_TRIES);
    // Its failure comes when the hang is over: the next one's report is no second try.
    d.next(&found(Verdict::Well));
    d.r.reported("shop", 1, None);
    assert!(d.next(&guest).report);
    assert!(!d.next(&guest).report);
}

#[test]
fn a_vm_that_is_gone_is_forgotten() {
    let mut d = Days::with("shop");
    d.next(&found(Verdict::Guest));
    assert_eq!(d.r.sizes(), (1, 1));
    d.running.clear();
    d.due();
    assert_eq!(d.r.sizes(), (0, 1));
    d.now += HOUR;
    d.due();
    assert_eq!(d.r.sizes(), (0, 0));
    // Its last asker comes back to nobody.
    assert_eq!(
        d.r.note("shop", &found(Verdict::Guest), d.now, none),
        Say::default()
    );
    assert_eq!(d.r.sizes(), (0, 0));
}

#[test]
fn the_days_counts_are_told_once() {
    let mut d = Days::with("shop");
    let today = unix_now();
    d.r.day_number = today / 86_400;
    d.next(&found(Verdict::Well));
    d.next(&found(Verdict::Guest));
    assert_eq!(d.r.day_over(today), None);
    let day = d.r.day_over(today + 86_400).unwrap();
    assert_eq!(day.verdicts, BTreeMap::from([("well", 1), ("guest", 1)]));
    assert_eq!(day.slowest, Duration::from_millis(30));
    assert_eq!(d.r.day_over(today + 86_400), None);
    assert_eq!(d.r.day_over(today + 2 * 86_400), Some(Day::default()));
}

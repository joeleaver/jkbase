//! The steps against a guest and a host that do as the test says, on a paused clock.

use super::super::check::NotNow;
use super::super::check::tests::Fake;
use super::super::judge::tests::still;
use super::super::judge::{Look, Why};
use super::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// What the guest and the host see of the steps.
#[derive(Default)]
struct Now {
    steps: Cell<u32>,
    on_copy: Cell<bool>,
}

struct Test {
    world: Fake,
    now: Rc<Now>,
    did: RefCell<Vec<Step>>,
    refuses: bool,
    cant_note: bool,
    is_copied_hung: bool,
    /// Turned off after so many steps.
    off_after: Option<u32>,
    told: RefCell<String>,
}

impl Test {
    /// `says` by the number of steps taken.
    fn new(on_copy: bool, says: impl Fn(u32) -> Answer + 'static) -> Self {
        let now = Rc::new(Now::default());
        now.on_copy.set(on_copy);
        let (n, m) = (now.clone(), now.clone());
        let mut world = Fake::new(move |_| says(n.steps.get()));
        world.signals = Box::new(move |_, s| s.device.as_mut().unwrap().on_copy = m.on_copy.get());
        Self {
            world,
            now,
            did: Default::default(),
            refuses: false,
            cant_note: false,
            is_copied_hung: false,
            off_after: None,
            told: Default::default(),
        }
    }

    fn does(&self, step: Step) -> Did {
        if self.refuses {
            return Did::Not("busy".into());
        }
        if self.cant_note {
            return Did::Never("full".into());
        }
        self.did.borrow_mut().push(step);
        self.now.steps.set(self.now.steps.get() + 1);
        Did::Made(None)
    }

    /// A look every five seconds, as a check has them.
    async fn after(&self, verdict: Verdict, looks: usize) -> Went {
        let mut found = Outcome::of(verdict);
        for _ in 0..looks {
            let at = Instant::now();
            found.looks.push(Look {
                at,
                answer: Answer::Open,
                signals: Some(still(at)),
            });
            sleep(Duration::from_secs(5)).await;
        }
        run(self, "shop", 1, &found).await
    }

    async fn after_guest(&self) -> Went {
        self.after(Verdict::Guest, 6).await
    }
}

impl Hands for Test {
    type World = Fake;

    fn world(&self) -> &Fake {
        &self.world
    }
    async fn pause_and_resume(&self, (): &()) -> Did {
        self.does(Step::PauseAndResume)
    }
    async fn off_the_copy(&self, (): &()) -> Did {
        let did = self.does(Step::OffTheCopy);
        self.now.on_copy.set(false);
        did
    }
    fn is_copied_hung(&self, (): &()) -> bool {
        self.is_copied_hung
    }
    fn is_off(&self) -> bool {
        self.off_after.is_some_and(|n| self.now.steps.get() >= n)
    }
    async fn report(&self, line: String) {
        self.told.borrow_mut().push_str(&line);
    }
}

const FIRST: [Step; 1] = [Step::PauseAndResume];
const BOTH: [Step; 2] = [Step::PauseAndResume, Step::OffTheCopy];

fn well_after(steps: u32) -> impl Fn(u32) -> Answer {
    move |n| match n >= steps {
        true => Answer::Done,
        false => Answer::Open,
    }
}

#[tokio::test(start_paused = true)]
async fn only_guest_leads_to_a_step() {
    for verdict in [
        Verdict::Well,
        Verdict::Failed("full".into()),
        Verdict::Busy,
        Verdict::Slow,
        Verdict::Host { own: true },
        Verdict::Host { own: false },
        Verdict::Silent,
        Verdict::CantTell(Why::Changes),
        Verdict::CantTell(Why::Unclear),
    ] {
        let t = Test::new(true, |_| Answer::Open);
        assert!(t.after(verdict, 6).await.last.is_none());
        assert!(t.did.borrow().is_empty() && t.world.asked.borrow().is_empty());
    }
}

/// Then no step is left. One that somebody is at work on may get it at the next check.
#[tokio::test(start_paused = true)]
async fn a_step_that_cant_be_noted_never_comes() {
    for cant_note in [true, false] {
        let mut t = Test::new(false, |_| Answer::Open);
        (t.cant_note, t.refuses) = (cant_note, !cant_note);
        let went = t.after_guest().await;
        assert!(went.steps.is_empty() && went.last.is_none());
        assert_eq!(went.never.is_some(), cant_note);
    }
}

/// Also after the hang was found, or between the two.
#[tokio::test(start_paused = true)]
async fn turned_off_no_further_step_is_taken() {
    for (off_after, did) in [(0, &BOTH[..0]), (1, &FIRST[..]), (2, &BOTH[..])] {
        let mut t = Test::new(true, |_| Answer::Open);
        t.off_after = Some(off_after);
        assert_eq!(t.after_guest().await.steps, did);
        assert_eq!(*t.did.borrow(), did);
    }
}

/// Each step once, the second only on a copy's device, and it is told which one helped.
#[tokio::test(start_paused = true)]
async fn the_steps_go_on_until_one_helps() {
    use Step::{OffTheCopy, PauseAndResume};
    for (on_copy, helps, did, healed_by) in [
        (false, 1, &FIRST[..], Some(PauseAndResume)),
        (true, 1, &FIRST, Some(PauseAndResume)),
        (false, 9, &FIRST, None),
        (true, 2, &BOTH, Some(OffTheCopy)),
        (true, 9, &BOTH, None),
    ] {
        let t = Test::new(on_copy, well_after(helps));
        let went = t.after_guest().await;
        assert_eq!((&went.steps[..], went.healed_by), (did, healed_by));
        assert_eq!(*t.did.borrow(), did);
        let last = went.last.unwrap().verdict;
        let found = healed_by.map_or(Verdict::Guest, |_| Verdict::Well);
        assert_eq!(last, found);
        assert_eq!(
            t.told.borrow().contains("no step helped"),
            healed_by.is_none()
        );
    }
}

/// The copy of a VM that hung before may be the last there is.
#[tokio::test(start_paused = true)]
async fn a_copy_begun_in_a_hang_goes_on() {
    let mut t = Test::new(true, |_| Answer::Open);
    t.is_copied_hung = true;
    assert_eq!(t.after_guest().await.steps, FIRST);
    assert!(t.now.on_copy.get() && t.told.borrow().contains("its copy goes on"));
}

/// Right before the step something doesn't fit: nothing is done.
#[tokio::test(start_paused = true)]
async fn the_last_look_can_end_it() {
    let ends = async |why: &str, t: Test| {
        let went = t.after_guest().await;
        assert!(went.steps.is_empty() && went.last.is_none(), "{why}");
        assert!(t.did.borrow().is_empty(), "{why}");
    };
    for answer in [Answer::Done, Answer::Silent, Answer::Odd] {
        ends("answer", Test::new(true, move |_| answer.clone())).await;
    }
    // Silent for longer than a doubt takes, then well: its number was open just once.
    let mut t = Test::new(true, |_| Answer::Open);
    t.world.says = Box::new(|n| match n {
        ..=6 => Answer::Silent,
        7 => Answer::Open,
        _ => Answer::Done,
    });
    ends("just begun", t).await;
    let hangs = || Test::new(true, |_| Answer::Open);
    let with = |change: fn(&mut Signals)| {
        let mut t = hangs();
        t.world.signals = Box::new(move |_, s| change(s));
        t
    };
    ends("open", with(|s| s.device.as_mut().unwrap().open = 1)).await;
    ends(
        "moves",
        with(|s| s.device.as_mut().unwrap().completed += 99),
    )
    .await;
    ends("firecracker", with(|s| s.firecracker_answers = false)).await;
    ends("host", with(|s| s.waits_for_disk = true)).await;
    ends("no device", with(|s| s.device = None)).await;
    ends("no CPU count", with(|s| s.cpu = None)).await;
    ends("spins", with(|s| s.cpu.as_mut().unwrap().used += 6_000_000)).await;
    ends(
        "waits for a CPU",
        with(|s| s.cpu.as_mut().unwrap().waited += 6_000_000),
    )
    .await;
    let mut t = hangs();
    t.world.own = Box::new(OwnDisk::Waits);
    ends("the host's own", t).await;
    for unchanged in [Some(false), None] {
        let mut t = hangs();
        t.world.unchanged = Box::new(move |_| unchanged);
        ends("changed", t).await;
    }
    let mut t = hangs();
    t.world.here = Err(|| NotNow::Changes);
    ends("gone", t).await;
    let mut t = hangs();
    t.refuses = true;
    ends("refused", t).await;
}

/// What the last look adds is a few seconds: the check's own looks must say that the VM had CPU to spare.
#[tokio::test(start_paused = true)]
async fn the_whole_check_is_looked_at_and_an_app_that_serves_hangs_too() {
    let t = Test::new(false, |_| Answer::Open);
    assert!(t.after(Verdict::Guest, 1).await.steps.is_empty());
    assert!(t.after(Verdict::Guest, 0).await.steps.is_empty());
    // A quarter of a CPU or so, as for the verdict.
    let mut t = Test::new(false, |_| Answer::Open);
    t.world.signals = Box::new(|_, s| s.cpu.as_mut().unwrap().used += 2_000_000);
    assert_eq!(t.after_guest().await.steps, FIRST);
}

/// The first step was made, and then the VM is another one or the verdict is: no second step.
#[tokio::test(start_paused = true)]
async fn after_a_step_all_is_looked_at_anew() {
    let mut t = Test::new(true, well_after(1));
    t.world.now = 2;
    let went = t.after_guest().await;
    assert_eq!((&went.steps[..], went.healed_by), (&FIRST[..], None));
    assert!(went.last.is_none(), "another VM's answer");
    let t = Test::new(true, |n| match n {
        0 => Answer::Open,
        _ => Answer::Silent,
    });
    let went = t.after_guest().await;
    assert_eq!(*t.did.borrow(), FIRST);
    assert_eq!(went.last.unwrap().verdict, Verdict::Silent);
}

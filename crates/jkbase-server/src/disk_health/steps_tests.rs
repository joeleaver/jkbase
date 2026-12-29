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
    is_copied_hung: bool,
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
            is_copied_hung: false,
            told: Default::default(),
        }
    }

    fn does(&self, step: Step) -> Did {
        if self.refuses {
            return Did::Not("busy".into());
        }
        self.did.borrow_mut().push(step);
        self.now.steps.set(self.now.steps.get() + 1);
        Did::Made(None)
    }

    async fn after(&self, verdict: Verdict) -> Went {
        let at = Instant::now();
        let found = Outcome {
            looks: vec![Look {
                at,
                answer: Answer::Open,
                signals: Some(still(at)),
            }],
            ..Outcome::of(verdict)
        };
        sleep(DOUBT).await;
        run(self, "shop", 1, &found).await
    }

    async fn after_guest(&self) -> Went {
        self.after(Verdict::Guest).await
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
        assert!(t.after(verdict).await.last.is_none());
        assert!(t.did.borrow().is_empty() && t.world.asked.borrow().is_empty());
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

//! The check against a VM that does as the test says, on a paused clock.

use super::super::judge::HANG;
use super::super::judge::tests::{device, still};
use super::*;
use std::cell::{Cell, RefCell};

type Says = Box<dyn Fn(u32) -> Answer>;
type With = Box<dyn Fn(u32, &mut Signals)>;

pub(in crate::disk_health) struct Fake {
    pub(in crate::disk_health) says: Says,
    pub(in crate::disk_health) asked: RefCell<Vec<u64>>,
    pub(in crate::disk_health) looked: Cell<u32>,
    pub(in crate::disk_health) signals: With,
    pub(in crate::disk_health) device: RefCell<Option<DeviceIo>>,
    pub(in crate::disk_health) own: Box<dyn Fn(Duration) -> OwnDisk>,
    pub(in crate::disk_health) own_asked: Cell<u32>,
    /// The number of looks after which it is another VM.
    pub(in crate::disk_health) same_for: u32,
    /// When somebody is at work on it, from the test's start.
    pub(in crate::disk_health) in_hands: Vec<std::ops::Range<Duration>>,
    pub(in crate::disk_health) began: Instant,
    pub(in crate::disk_health) unchanged: bool,
    /// Which VM it is once an answer is there; it was 1.
    pub(in crate::disk_health) now: u64,
    pub(in crate::disk_health) here: Result<(), fn() -> NotNow>,
}

impl Fake {
    pub(in crate::disk_health) fn new(says: impl Fn(u32) -> Answer + 'static) -> Self {
        Self {
            says: Box::new(says),
            asked: Default::default(),
            looked: Cell::new(0),
            signals: Box::new(|_, _| {}),
            device: RefCell::new(Some(device())),
            own: Box::new(|_| OwnDisk::Answers),
            own_asked: Cell::new(0),
            same_for: u32::MAX,
            in_hands: vec![],
            began: Instant::now(),
            unchanged: true,
            now: 1,
            here: Ok(()),
        }
    }

    async fn check(&self) -> Outcome {
        check(self, "shop", &Before::default()).await
    }
}

impl World for Fake {
    type Vm = ();

    async fn vm(&self, _: &str) -> Result<(), NotNow> {
        self.here.map_err(|why| why())
    }
    fn incarnation(&self, (): &()) -> u64 {
        1
    }
    async fn current(&self, _: &str) -> Option<u64> {
        (self.asked.borrow().len() as u32 <= self.same_for).then_some(self.now)
    }
    async fn is_same(&self, (): &()) -> bool {
        let now = self.began.elapsed();
        let is_taken = self.in_hands.iter().any(|t| t.contains(&now));
        !is_taken && self.asked.borrow().len() as u32 <= self.same_for
    }
    async fn is_unchanged(&self, (): &()) -> bool {
        self.unchanged
    }
    async fn ask(&self, (): &(), number: u64) -> Answer {
        let mut asked = self.asked.borrow_mut();
        asked.push(number);
        (self.says)(asked.len() as u32)
    }
    async fn device(&self, (): &()) -> Option<DeviceIo> {
        self.device.borrow().clone()
    }
    async fn signals(&self, (): &()) -> Option<Signals> {
        let mut s = still(Instant::now());
        (self.signals)(self.looked.replace(self.looked.get() + 1), &mut s);
        Some(s)
    }
    fn own_disk(&self, since: Instant) -> OwnDisk {
        self.own_asked.set(self.own_asked.get() + 1);
        (self.own)(since.elapsed())
    }
    fn number(&self) -> Option<u64> {
        Some(7)
    }
}

#[tokio::test(start_paused = true)]
async fn a_well_guest_costs_one_question() {
    let w = Fake::new(|_| Answer::Done);
    let o = w.check().await;
    assert_eq!((&o.verdict, o.device), (&Verdict::Well, Some(device())));
    assert_eq!(*w.asked.borrow(), [7]);
    assert_eq!((w.looked.get(), w.own_asked.get()), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn it_asks_the_same_again_until_the_number_is_done() {
    let w = Fake::new(|n| if n < 4 { Answer::Open } else { Answer::Done });
    assert_eq!(w.check().await.verdict, Verdict::Well);
    assert_eq!(*w.asked.borrow(), [7; 4]);
    // Nor was anybody bothered for less than two seconds.
    assert_eq!((w.looked.get(), w.own_asked.get()), (0, 0));
    // A single silent answer is nothing.
    let w = Fake::new(|n| if n == 1 { Answer::Silent } else { Answer::Done });
    assert_eq!(w.check().await.verdict, Verdict::Well);
}

#[tokio::test(start_paused = true)]
async fn a_hang_takes_thirty_seconds_and_is_the_guests() {
    let w = Fake::new(|_| Answer::Open);
    let o = w.check().await;
    assert_eq!(o.verdict, Verdict::Guest);
    assert!(o.is_quiet);
    assert!(
        o.took >= HANG && o.took < HANG + ASK_AGAIN * 2,
        "{:?}",
        o.took
    );
    assert!((5..=8).contains(&w.looked.get()), "{}", w.looked.get());
    assert!(w.asked.borrow().len() < 30);
}

#[tokio::test(start_paused = true)]
async fn an_old_agent_and_an_error_end_it() {
    for answer in [Answer::NoDisk, Answer::Odd, Answer::Untried("taken".into())] {
        let a = answer.clone();
        let w = Fake::new(move |_| a.clone());
        assert!(matches!(w.check().await.verdict, Verdict::CantTell(_)));
        assert_eq!(w.asked.borrow().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn an_answer_of_another_vm_counts_for_nothing() {
    let changes = Verdict::CantTell(Why::Changes);
    let mut w = Fake::new(|_| Answer::Done);
    w.same_for = 0;
    assert_eq!(w.check().await.verdict, changes);
    let mut w = Fake::new(|_| Answer::Open);
    w.same_for = 6;
    assert_eq!(w.check().await.verdict, changes);
    assert_eq!(w.asked.borrow().len(), 7);
    // Cut off or switched off meanwhile, which only the store knows.
    let mut w = Fake::new(|_| Answer::Silent);
    w.unchanged = false;
    assert_eq!(w.check().await.verdict, changes);
    w.here = Err(|| NotNow::Changes);
    w.asked.borrow_mut().clear();
    assert_eq!(w.check().await.verdict, changes);
    assert!(w.asked.borrow().is_empty());
}

/// As a mail VM's fence is looked at. Somebody who takes longer, leaves another VM or another device, may
/// have done anything: then it starts over.
#[tokio::test(start_paused = true)]
async fn a_moment_in_somebodys_hands_doesnt_start_it_over() {
    let ms = Duration::from_millis;
    // Longer than the pause between two asks, so that it is seen.
    let taken = |for_: Duration| vec![ms(9_000)..ms(9_000) + for_, ms(24_000)..ms(26_200)];
    for (answer, verdict) in [
        (Answer::Open, Verdict::Guest),
        (Answer::Silent, Verdict::Silent),
    ] {
        let mut w = Fake::new(move |_| answer.clone());
        w.in_hands = taken(ms(2_200));
        let o = w.check().await;
        assert_eq!(o.verdict, verdict);
        assert!(o.took >= HANG);
        let all = w.began.elapsed();
        assert!(all > o.took + ms(100) && all < HANG + ms(10_000), "{all:?}");
    }
    let changes = Verdict::CantTell(Why::Changes);
    let mut w = Fake::new(|_| Answer::Open);
    w.in_hands = taken(IN_HANDS + ms(2_200));
    assert_eq!(w.check().await.verdict, changes);
    let mut w = Fake::new(|_| Answer::Open);
    (w.in_hands, w.now) = (taken(ms(2_200)), 2);
    assert_eq!(w.check().await.verdict, changes);
    let mut w = Fake::new(|_| Answer::Open);
    w.in_hands = taken(ms(2_200));
    w.device.borrow_mut().as_mut().unwrap().number = "7:9".into();
    assert_eq!(w.check().await.verdict, changes);
}

#[tokio::test(start_paused = true)]
async fn a_host_that_hangs_ends_it_too() {
    let host = Verdict::Host { own: true };
    let mut w = Fake::new(|_| Answer::Open);
    w.own = Box::new(OwnDisk::Waits);
    assert_eq!(w.check().await.verdict, host);
    // Not even the store can be read.
    w.here = Err(|| NotNow::Hangs);
    assert_eq!(w.check().await.verdict, host);
    w.own = Box::new(|_| OwnDisk::Answers);
    let o = w.check().await;
    assert_eq!(o.verdict, Verdict::CantTell(Why::Unclear));
}

#[tokio::test(start_paused = true)]
async fn it_always_ends() {
    let mut w = Fake::new(|n| match n % 3 {
        0 => Answer::Open,
        _ => Answer::Silent,
    });
    w.signals = Box::new(|_, s| s.device = None);
    w.own = Box::new(|_| OwnDisk::Waits(Duration::from_secs(1)));
    let o = w.check().await;
    assert_eq!(o.verdict, Verdict::CantTell(Why::Unclear));
    assert!(o.took < super::super::judge::LONGEST + ASK_AGAIN * 2);
}

#[tokio::test(start_paused = true)]
async fn a_device_that_wrote_is_left_alone_but_not_for_the_checks_own_write() {
    let w = Fake::new(|_| Answer::Done);
    let mut before = Before {
        unless_busy: Some(device()),
        signals: None,
    };
    w.device.borrow_mut().as_mut().unwrap().writes += OWN_WRITES;
    let o = check(&w, "shop", &before).await;
    assert_eq!(o.verdict, Verdict::Well);
    w.device.borrow_mut().as_mut().unwrap().writes += 1;
    w.asked.borrow_mut().clear();
    let o = check(&w, "shop", &before).await;
    assert_eq!(
        (o.verdict, o.device),
        (Verdict::Busy, w.device.borrow().clone())
    );
    assert!(w.asked.borrow().is_empty());
    // Another device's count says nothing, nor does none.
    before.unless_busy.as_mut().unwrap().number = "7:9".into();
    assert_eq!(check(&w, "shop", &before).await.verdict, Verdict::Well);
    before.unless_busy = Some(device());
    *w.device.borrow_mut() = None;
    assert_eq!(check(&w, "shop", &before).await.verdict, Verdict::Well);
}

/// The strict rule looks at the time between two checks as well.
#[tokio::test(start_paused = true)]
async fn what_moved_since_the_check_before_isnt_quiet() {
    let w = Fake::new(|_| Answer::Open);
    let mut then = still(Instant::now());
    tokio::time::sleep(Duration::from_secs(30)).await;
    let before = |s: &Signals| Before {
        unless_busy: None,
        signals: Some(s.clone()),
    };
    assert!(check(&w, "shop", &before(&then)).await.is_quiet);
    then.device.as_mut().unwrap().completed -= OWN_WRITES + 1;
    let o = check(&w, "shop", &before(&then)).await;
    assert_eq!((o.verdict, o.is_quiet), (Verdict::Guest, false));
}

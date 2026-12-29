//! What a move goes by, against a guest that does as the test says, on a paused clock.

use super::super::check::tests::Fake;
use super::super::judge::{Answer, OwnDisk, Signals};
use super::super::moved::tests::counted;
use super::*;
use crate::adoption::proc_starttime;
use crate::offsite::disk_answers::Refused;
use std::sync::atomic::{AtomicBool, Ordering};

/// `id` hung after a move of a server before this one.
pub(crate) fn hung(shared: &Shared, id: &str, fc: &FcProcess) {
    shared.moves.keep(shared.moves.hung(id, fc).unwrap());
}

pub(crate) fn moves_of(shared: &Shared) -> &Moves {
    &shared.moves
}

pub(crate) fn shared() -> (tempfile::TempDir, Shared) {
    let dir = tempfile::tempdir().unwrap();
    let shared = Shared::new(dir.path(), dir.path());
    (dir, shared)
}

async fn before(w: &Fake) -> Result<Known, NoBaseline> {
    baseline(w, "shop").await.map(|b| b.known)
}

#[tokio::test(start_paused = true)]
async fn what_is_known_before_a_move() {
    let failed = || Answer::Failed("full".into());
    for (says, known) in [
        (Answer::Done, Known::Well),
        (failed(), Known::Failed),
        // An older agent, and one that answers anything: moved as ever.
        (Answer::NoDisk, Known::Unsaid),
        (Answer::Odd, Known::Unsaid),
        (Answer::Untried("taken".into()), Known::Unsaid),
        (Answer::Open, Known::Hung),
        (Answer::Silent, Known::Hung),
    ] {
        let a = says.clone();
        assert_eq!(
            before(&Fake::new(move |_| a.clone())).await,
            Ok(known),
            "{says:?}"
        );
    }
    let mut w = Fake::new(|_| panic!("asked"));
    for (here, is) in [
        ((|| NotNow::CutOff(1)) as fn() -> _, Ok(Known::CutOff)),
        (|| NotNow::Changes, Err(NoBaseline::Changes)),
        (|| NotNow::Hangs, Err(NoBaseline::Late)),
    ] {
        w.here = Err(here);
        assert_eq!(before(&w).await, is);
    }
    // The host's own disk hangs: nothing is moved.
    let mut w = Fake::new(|_| Answer::Open);
    w.own = Box::new(OwnDisk::Waits);
    assert_eq!(before(&w).await, Err(NoBaseline::Late));
    // The answer was another's.
    let mut w = Fake::new(|_| Answer::Odd);
    w.same_for = 0;
    assert_eq!(before(&w).await, Err(NoBaseline::Changes));
    // Or there is another one right after it.
    let mut w = Fake::new(|_| Answer::Done);
    w.now = 2;
    assert_eq!(before(&w).await, Err(NoBaseline::Changes));
}

async fn seen(w: &Fake, known: Known, arrived: Option<Result<bool, ()>>) -> Seen {
    let (_dir, shared) = shared();
    let arrived =
        arrived.map(|a| -> Arrived { Arc::new(move || a.map_err(|()| anyhow::anyhow!("?"))) });
    let after = After {
        id: "shop",
        before: Baseline {
            incarnation: 1,
            known,
        },
        arrived,
    };
    timeout(Duration::from_secs(600), look(w, &shared, &after))
        .await
        .unwrap_or(Seen::Not("still looking"))
}

#[tokio::test(start_paused = true)]
async fn what_counts_after_a_move() {
    use Known::*;
    let failed = || Answer::Failed("io".into());
    let is_no = |s: Seen| matches!(s, Seen::Not(_));
    for (known, says, counts) in [
        (Well, Answer::Done, true),
        (Well, failed(), false),
        // It spoke of its disk before: then it has to go on.
        (Well, Answer::NoDisk, false),
        (Well, Answer::Odd, false),
        (Failed, failed(), true),
        (Failed, Answer::Done, true),
        (Failed, Answer::Odd, false),
        (Unsaid, Answer::NoDisk, true),
        (Unsaid, Answer::Odd, true),
        (Unsaid, Answer::Done, true),
        (Unsaid, failed(), true),
    ] {
        let a = says.clone();
        let s = seen(&Fake::new(move |_| a.clone()), known, Some(Ok(true))).await;
        assert_eq!(s == Seen::Counts, counts, "{known:?} {says:?}: {s:?}");
        assert_eq!(is_no(s), !counts, "{known:?} {says:?}: {s:?}");
    }
    for known in [Well, Failed, Unsaid] {
        for says in [Answer::Open, Answer::Silent] {
            let a = says.clone();
            let w = Fake::new(move |_| a.clone());
            assert_eq!(
                seen(&w, known, None).await,
                Seen::Hangs,
                "{known:?} {says:?}"
            );
        }
    }
    // No move is blamed for those.
    for known in [Hung, CutOff] {
        let w = Fake::new(|_| panic!("asked"));
        assert_eq!(seen(&w, known, None).await, Seen::Counts);
    }
}

/// Each look at the signals takes the 5 s it may, and each silence the 2 s an answer is waited for.
#[tokio::test(start_paused = true)]
async fn a_hang_is_told_while_its_copy_still_waits() {
    let sec = Duration::from_secs;
    for (says, answer) in [(Answer::Open, sec(0)), (Answer::Silent, sec(2))] {
        for look in [sec(0), sec(5)] {
            let a = says.clone();
            let mut w = Fake::new(move |_| a.clone());
            w.takes = (answer, look);
            let began = Instant::now();
            assert_eq!(seen(&w, Known::Well, None).await, Seen::Hangs);
            let took = began.elapsed();
            assert!(took < SETTLES, "{says:?}, looks of {look:?}: {took:?}");
        }
    }
}

/// The copy of such a one is void, but no move is blamed; nor is it taken for one that hung before.
#[tokio::test(start_paused = true)]
async fn a_vm_that_may_be_short_of_cpu_isnt_said_to_hang() {
    for says in [Answer::Open, Answer::Silent] {
        let starved = || {
            let a = says.clone();
            let mut w = Fake::new(move |_| a.clone());
            w.signals = Box::new(|n, s: &mut Signals| {
                s.cpu.as_mut().unwrap().waited += u64::from(n) * 6_000_000;
            });
            w
        };
        assert_eq!(before(&starved()).await, Err(NoBaseline::Late), "{says:?}");
        let s = seen(&starved(), Known::Well, None).await;
        assert_eq!(s, Seen::Not("still looking"), "{says:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_guest_that_says_it_wrote_and_didnt_isnt_believed() {
    let done = || Fake::new(|_| Answer::Done);
    let is_no = |s: Seen| matches!(s, Seen::Not(_));
    assert!(is_no(seen(&done(), Known::Well, Some(Ok(false))).await));
    assert!(is_no(seen(&done(), Known::Well, Some(Err(()))).await));
    // After the way back there is nothing to compare with.
    assert_eq!(seen(&done(), Known::Well, None).await, Seen::Counts);
}

#[tokio::test(start_paused = true)]
async fn the_hosts_hang_and_another_vms_answer_blame_nobody() {
    let is_no = |s: Seen| matches!(s, Seen::Not(_));
    let mut w = Fake::new(|_| Answer::Open);
    w.own = Box::new(OwnDisk::Waits);
    assert!(is_no(seen(&w, Known::Well, None).await));
    for says in [Answer::Done, Answer::Open] {
        let mut w = Fake::new(move |_| says.clone());
        w.now = 2;
        assert!(is_no(seen(&w, Known::Well, None).await));
        w.same_for = 0;
        assert!(is_no(seen(&w, Known::Well, None).await));
    }
}

/// A look whose finding comes after `late`.
fn look_that(found: Option<Seen>, late: Duration) -> Look {
    let (say, seen) = watch::channel(None);
    let task = tokio::spawn(async move {
        sleep(late).await;
        say.send_replace(Some(found.expect("the test's: a look that panics")));
    });
    let moved = Instant::now();
    Look { task, seen, moved }
}

/// A look that found a hang.
pub(crate) fn hangs() -> Look {
    look_that(Some(Seen::Hangs), Duration::ZERO)
}

/// The look at a guest that was well, and hangs since its move until `healed`. In a `LocalSet`.
pub(crate) fn hangs_until(
    shared: &Shared,
    id: &'static str,
    fc: FcProcess,
    healed: Arc<AtomicBool>,
) -> Look {
    let known = Known::Well;
    shared.moves.moved(id, &fc, known, "tenant t".into());
    let (say, seen) = watch::channel(None);
    let (shared, moved) = (shared.clone(), Instant::now());
    let task = tokio::task::spawn_local(async move {
        let w = Fake::new(move |_| match healed.load(Ordering::SeqCst) {
            true => Answer::Done,
            false => Answer::Silent,
        });
        let before = Baseline {
            incarnation: 1,
            known,
        };
        let after = After {
            id,
            before,
            arrived: Some(Arc::new(|| Ok(true))),
        };
        look_there(&w, &shared, &after, &fc, say).await;
    });
    Look { task, seen, moved }
}

#[tokio::test(start_paused = true)]
async fn a_copy_waits_for_its_guest_but_not_long() {
    let soon = SETTLES / 2;
    look_that(Some(Seen::Counts), soon)
        .was_well()
        .await
        .unwrap();
    let e = look_that(Some(Seen::Hangs), soon).was_well().await;
    assert!(e.unwrap_err().is::<NoAnswer>());
    for (found, late) in [
        (Some(Seen::Not("why")), soon),
        (Some(Seen::Counts), SETTLES * 2),
        (None, soon),
    ] {
        let began = Instant::now();
        let e = look_that(found, late).was_well().await.unwrap_err();
        assert!(!e.is::<NoAnswer>());
        assert_eq!(e.is::<SlowAnswer>(), late > SETTLES);
        assert!(began.elapsed() <= SETTLES + AGAIN);
    }
    // Read for longer than that: it is known, and nobody waits.
    let look = look_that(Some(Seen::Counts), soon);
    sleep(SETTLES * 3).await;
    look.was_well().await.unwrap();
    // The way back waits for the same, and not once more.
    for (late, waits) in [(soon, soon), (SETTLES * 2, SETTLES)] {
        let look = look_that(Some(Seen::Hangs), late);
        let began = Instant::now();
        look.over().await;
        let _ = look.was_well().await;
        look.over().await;
        let took = began.elapsed();
        assert!(took >= waits && took <= waits + AGAIN, "{took:?}");
    }
    // It ends with its copy.
    let look = look_that(Some(Seen::Counts), soon);
    let mut seen = look.seen.clone();
    drop(look);
    assert!(seen.changed().await.is_err());
}

async fn checked(w: Fake) -> Outcome {
    check(&w, "shop", &Before::default()).await
}

/// The five-minute check had the VM's turn, and its step healed the hang before the look saw it.
#[tokio::test(start_paused = true)]
async fn a_hang_that_was_healed_meanwhile_voids_the_copy() {
    let (_dir, shared) = shared();
    let pid = std::process::id();
    let starttime = proc_starttime(pid).unwrap();
    let fc = FcProcess { pid, starttime };
    let healed = Arc::new(AtomicBool::new(true));
    let local = tokio::task::LocalSet::new();
    let run = local.run_until(async {
        let hang = checked(Fake::new(|_| Answer::Open)).await;
        hangs_meanwhile(&shared.moves, "shop", &hang);
        let look = hangs_until(&shared, "shop", fc, healed);
        assert!(!shared.moves.has_hung(&fc), "no move of it was known");
        hangs_meanwhile(&shared.moves, "shop", &hang);
        assert!(look.was_well().await.unwrap_err().is::<NoAnswer>());
        assert_eq!(shared.moves.may_move(&fc), Err(Refused::Hung));
    });
    run.await;
}

/// The same after the way back, whose look finds a well guest too. Only a hang counts, and only until the
/// look is over.
#[tokio::test(start_paused = true)]
async fn a_hang_that_was_healed_after_the_way_back_is_marked_and_counted() {
    let starved = || {
        let mut w = Fake::new(|_| Answer::Silent);
        w.signals = Box::new(|n, s: &mut Signals| {
            s.cpu.as_mut().unwrap().waited += u64::from(n) * 6_000_000;
        });
        w
    };
    let pid = std::process::id();
    let starttime = proc_starttime(pid).unwrap();
    let fc = FcProcess { pid, starttime };
    for (guest, is_over, hangs) in [
        (Fake::new(|_| Answer::Open), false, true),
        (Fake::new(|_| Answer::Silent), false, true),
        (starved(), false, false),
        (Fake::new(|_| Answer::Open), true, false),
    ] {
        let (_dir, shared) = shared();
        let moves = &shared.moves;
        moves.moved("shop", &fc, Known::Well, "tenant t".into());
        moves.told("shop", &fc, Way::There);
        let back = moves.back("shop", &fc, "tenant t".into());
        assert!(!back.in_doubt);
        let after = After {
            id: "shop",
            before: Baseline {
                incarnation: 1,
                known: back.known,
            },
            arrived: None,
        };
        let healed = Fake::new(|_| Answer::Done);
        if is_over {
            look_back(&healed, &shared, &after, &fc).await;
        }
        hangs_meanwhile(moves, "shop", &checked(guest).await);
        look_back(&healed, &shared, &after, &fc).await;
        assert_eq!(moves.may_move(&fc).is_err(), hangs);
        assert_eq!(counted(moves), usize::from(hangs));
    }
}

#[tokio::test]
async fn a_hang_is_blamed_once() {
    let (_dir, shared) = shared();
    let pid = std::process::id();
    let starttime = proc_starttime(pid).unwrap();
    let fc = FcProcess { pid, starttime };
    shared.moves.may_move(&fc).unwrap();
    blame(&shared.moves, "shop", &fc, Way::There);
    blame(&shared.moves, "shop", &fc, Way::Back);
    assert_eq!(shared.moves.may_move(&fc), Err(Refused::Hung));
}

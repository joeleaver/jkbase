//! What the steps after a restore may not do, however slow their VM is and whoever asks meanwhile, and
//! who gets in before they are done: nobody.

use super::*;
use crate::boot::mailbox_ports::backend;
use jkbase_proxy::mail_ports::MailLookup;

/// At every step of the driver's own run, asked as the ports for mail apps ask. That incoming mail goes by
/// the same state is shown in `hold_tests`.
#[tokio::test]
async fn nobody_gets_in_until_it_is_through() {
    for at in [
        Reached::Up,
        Reached::RemadeListed,
        Reached::AccountsMade,
        Reached::AccountsNoted,
        Reached::Cancelled,
        Reached::Renewed,
        Reached::AllDone,
    ] {
        let mut w = world(KIMS).await;
        // The VM is up, so a wake would work.
        let wake: jkbase_proxy::WakeCallback = Arc::new(|_| Box::pin(async { Ok(String::new()) }));
        let ports = backend(w.r.store.clone(), w.r.keeper.platform.clone(), wake);
        let mbx_id = w.r.plane().mbx_id;
        w.with(|f| f.stops_at = Some(at));
        w.r.no_pause();
        let mut steps = w.halted().await.expect("it stops there");
        // The VM is up, and yet:
        assert_eq!(w.r.vm().await, Some(VmLifecycle::Running));
        assert_eq!(ports.find(&mbx_id), MailLookup::TryAgain, "{at:?}");
        assert!(ports.wake(ID).await.is_err(), "{at:?}");
        assert!(ports.running(ID).await.is_none(), "{at:?}");
        steps.abort_all();
        while steps.join_next().await.is_some() {}
        w.next_server();
        w.round().await;
        w.is_through();
        assert!(matches!(ports.find(&mbx_id), MailLookup::Serve(_)));
    }
}

/// The disk says that it is through, and the server was killed before the row did, or is about to write
/// it: nothing is cancelled any more, and nobody is told that it will be.
#[tokio::test]
async fn a_drop_that_comes_too_late_says_so() {
    let w = world(KIMS).await;
    let plane = w.r.plane();
    w.r.store.note_restore_failure(&plane, "why", 5).unwrap();
    let ends = w.r.keeper.restore_ends.lock().await;
    let asked = w.r.keeper.drop_restored_queue("shop", AT, "ann");
    tokio::pin!(asked);
    let early = timeout(Duration::from_millis(50), &mut asked).await;
    assert!(early.is_err(), "it answers while the end is written");
    restore_mark::say_through(w.r.dir.path(), &plane, 6).unwrap();
    drop(ends);
    assert_eq!(asked.await.unwrap(), QueueDrop::NotHeld);
    assert_eq!(w.restore().queue_dropped, None);
}

/// A VM may draw out the clearing: whether it hangs, and whether its disk grows, is looked at all the same.
#[tokio::test]
async fn the_next_steps_dont_wait_for_the_clearing() {
    let mut w = world(KIMS).await;
    w.round().await;
    w.is_through();
    let calls = w.vm.calls.load(Ordering::Relaxed);
    w.with(|f| f.hangs_at = Some(calls + 1));
    w.r.no_pause();
    let mut clearing = w.halted().await.expect("it is at the clearing");
    // Another round ends, and begins no second one.
    let next = timeout(Duration::from_secs(5), w.r.round(true)).await;
    next.expect("a step waits for it");
    assert_eq!(w.vm.calls.load(Ordering::Relaxed), calls);
    clearing.abort_all();
    while clearing.join_next().await.is_some() {}
    w.with(|_| ());
    w.vm.state.lock().unwrap().turn(&[]);
    w.round().await;
    w.round().await;
    assert!(!w.restore().may_have_parked());
}

/// Switched off during a clearing that hangs: the very next round takes its VM down.
#[tokio::test]
async fn a_plane_goes_down_during_its_clearing() {
    let mut w = world(KIMS).await;
    w.round().await;
    let calls = w.vm.calls.load(Ordering::Relaxed);
    w.with(|f| f.hangs_at = Some(calls + 1));
    w.r.no_pause();
    let _clearing = w.halted().await.expect("it is at the clearing");
    assert_eq!(w.r.vm().await, Some(VmLifecycle::Running));
    edit_mailbox_plane(&w.r.store, "shop", |p| {
        (p.state, p.state_seq) = (PlaneState::Off, p.state_seq + 1);
    });
    w.r.round(true).await;
    assert_ne!(w.r.vm().await, Some(VmLifecycle::Running));
}

/// A step that never ends, in the queue's part, whose single calls have limits of their own: the limit for
/// all of them ends the try and its VM, and the reason is on record.
#[tokio::test(start_paused = true)]
async fn all_steps_together_have_an_end() {
    let mut w = world(KIMS).await;
    w.with(|f| f.stops_at = Some(Reached::Cancelled));
    let begun = Instant::now();
    w.r.round(true).await;
    let took = begun.elapsed();
    assert!(took >= STEPS_MOST, "{took:?}");
    assert!(took < STEPS_MOST + Duration::from_secs(600), "{took:?}");
    w.is_shut("it took over");
    assert_ne!(w.r.vm().await, Some(VmLifecycle::Running));
}

/// What was done can't be written down: a row says no more who may sign in, so nothing opens by it.
#[tokio::test]
async fn what_cant_be_written_down_opens_nothing() {
    let mut w = world(KIMS).await;
    let (store, plane) = (w.r.store.clone(), w.r.plane());
    let jo = w.row("jo");
    let good = serde_json::to_vec(&jo).unwrap();
    let (s, mbx) = (store.clone(), plane.mbx_id.clone());
    // Read before, gone when the results are to be entered.
    let act: Act = Box::new(move || put_raw_mailbox(&s, &mbx, JO, b"{"));
    w.with(|f| f.acts_at = Some((Reached::AccountsMade, act)));
    w.round().await;
    w.is_shut("can't be written down");
    assert_eq!(w.waiting().len(), 4, "no letter was touched");
    put_raw_mailbox(&store, &plane.mbx_id, JO, &good);
    w.with(|_| ());
    w.round().await;
    assert_eq!(w.r.plane().state, PlaneState::On);
}

use super::*;
use tokio::time::{advance, timeout};

const PATIENCE: Duration = Duration::from_secs(5);

fn to(vm: usize, mailbox: usize) -> MailboxTarget {
    MailboxTarget {
        mbx_id: format!("mbx-{vm}"),
        mailbox_id: format!("mb-{mailbox}"),
    }
}

async fn take(p: &Places, vm: usize, mailbox: usize) -> Option<Place> {
    let place = timeout(PATIENCE, p.take(&to(vm, mailbox))).await;
    place.ok().flatten()
}

#[tokio::test(start_paused = true)]
async fn whoever_holds_all_they_can_leaves_everybody_a_first_place() {
    let p = Places::default();
    let mut held = Vec::new();
    // Each takes as much as it gets.
    for vm in 1..FIRST {
        for mailbox in 0..5 {
            held.extend(take(&p, vm, mailbox).await);
        }
    }
    assert_eq!(held.len(), FIRST - 1 + MORE);
    let begun = Instant::now();
    let honest = take(&p, 0, 0).await;
    assert!(honest.is_some() && begun.elapsed().is_zero());
    assert!(take(&p, 0, 0).await.is_none(), "one at a time of a mailbox");
    drop(honest);
    assert!(take(&p, 0, 0).await.is_some());
}

#[tokio::test(start_paused = true)]
async fn one_vm_has_three_and_one_after_it_was_slow() {
    let p = Places::default();
    let mut held = Vec::new();
    for mailbox in 0..5 {
        held.extend(take(&p, 1, mailbox).await);
    }
    assert_eq!(held.len(), 1 + MORE_PER_VM);
    held.clear();

    p.took("mbx-1", SLOW, false);
    assert!(p.rests("mbx-1") && !p.rests("mbx-2"));
    advance(SLOW).await;
    assert!(!p.rests("mbx-1"));
    held.extend(take(&p, 1, 0).await);
    assert!(held.len() == 1 && take(&p, 1, 1).await.is_none());
    p.took("mbx-1", Duration::from_secs(1), true);
    assert!(take(&p, 1, 1).await.is_some(), "a quick one makes it good");
}

#[tokio::test(start_paused = true)]
async fn it_rests_longer_each_time_and_never_for_long() {
    let p = Places::default();
    let mut last = Duration::ZERO;
    for _ in 0..70 {
        // Slow together: that is once. A quick one beside them ends no rest.
        p.took("mbx-1", SLOW, false);
        p.took("mbx-1", SLOW, false);
        p.took("mbx-1", Duration::ZERO, true);
        let begun = Instant::now();
        while p.rests("mbx-1") {
            advance(Duration::from_secs(1)).await;
        }
        let rest = begun.elapsed();
        assert!(
            rest >= SLOW && rest >= last && rest <= REST_MOST,
            "{rest:?}"
        );
        last = rest;
    }
    assert_eq!(last, REST_MOST);
    advance(FORGET).await;
    p.took("mbx-2", Duration::ZERO, true);
    assert!(!p.is_slow("mbx-1"));
}

/// One that is slow and honest: its queue goes on at half its speed, however long that is.
#[tokio::test(start_paused = true)]
async fn letters_that_arrive_slowly_earn_no_longer_rests() {
    let p = Places::default();
    let rest = async || {
        let begun = Instant::now();
        while p.rests("mbx-1") {
            advance(Duration::from_secs(1)).await;
        }
        begun.elapsed()
    };
    for _ in 0..20 {
        p.took("mbx-1", SLOW, true);
        assert_eq!(rest().await, SLOW);
        assert!(p.is_slow("mbx-1"));
    }
    for want in [SLOW, 2 * SLOW] {
        p.took("mbx-1", SLOW, false);
        assert_eq!(rest().await, want);
    }
    p.took("mbx-1", SLOW, true);
    assert_eq!(rest().await, SLOW);
}

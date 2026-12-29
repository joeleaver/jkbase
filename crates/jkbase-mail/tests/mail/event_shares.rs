//! The SES event poller's hand, shared by project: one project's stuck events never stop another
//! project's from being received and applied, and a whole outage still holds everything without
//! spending a receive.

use crate::common;

use common::events::*;
use common::*;
use jkbase_mail::events::{CHUNK, HELD_MAX, HOLD_MAX, IN_HAND_SECS};

/// One project whose events the server always fails on (a per-project 5xx) fills the hand and
/// keeps sending. Another project's event is still received and applied within a few rounds:
/// the receive goes on, and the stuck project's events past [`HELD_MAX`] are parked in the queue
/// for the rest of their hold, not lost, not received again, and not in the dead-letter queue.
#[tokio::test]
async fn one_project_cannot_fill_the_hand() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let pid = edge.capture.captured()[0].provider_id.clone();
    let flaky = Flaky::new(h.policy.clone(), false, Some("p-stuck".into()));
    let p = poller(&edge.events, flaky.clone());
    let stuck = complaint_from("p-stuck", "prj-stuck");
    for i in 0..HELD_MAX {
        push_event(&edge.events, &format!("n-stuck-{i}"), &stuck);
    }
    while p.holding() < HELD_MAX {
        p.pass().await.unwrap();
    }
    // More of the stuck project's, then the other project's complaint behind them.
    for i in 0..2 * CHUNK {
        push_event(&edge.events, &format!("n-more-{i}"), &stuck);
    }
    let q = push_event(&edge.events, "n-other", &complaint_from(&pid, "prj-other"));
    let mut parked = 0;
    for _ in 0..4 {
        let st = p.pass().await.unwrap();
        parked += st.parked;
        assert!(p.holding() <= HELD_MAX, "{} in hand", p.holding());
    }
    assert_eq!(edge.events.deleted(), vec![q]);
    assert_eq!(h.store.list_mail_suppressions(PROJECT).unwrap().len(), 1);
    assert_eq!(parked, 2 * CHUNK);
    assert_eq!(p.holding(), HELD_MAX);
    // Every stuck event is still hidden after one receive: parked ones for the rest of their
    // hold, so parking spent nothing a hold wouldn't have.
    let ids = edge.events.ids();
    assert_eq!(ids.len(), HELD_MAX + 2 * CHUNK);
    let long: Vec<_> = ids
        .iter()
        .filter(|id| edge.events.visibility(id) > Some(IN_HAND_SECS))
        .collect();
    assert_eq!(long.len(), 2 * CHUNK);
    for id in &ids {
        assert!(edge.events.in_flight(id), "{id}");
        assert_eq!(edge.events.receives(id), Some(1), "{id}");
        assert!(edge.events.visibility(id) <= Some(HOLD_MAX.as_secs() as u32));
    }
    assert!(edge.events.dead().is_empty());
}

/// With the server down for everyone (two projects' events failing, none answered), the hand
/// fills to [`HELD_MAX`] and then nothing more is received: the rest wait in the queue, spending
/// no receive, and nothing is parked. Once the server answers a retry, receiving resumes.
#[tokio::test]
async fn a_whole_outage_holds_everything() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    let flaky = Flaky::new(h.policy.clone(), true, None);
    let p = poller(&edge.events, flaky.clone());
    let n = HELD_MAX + 2 * CHUNK;
    let ids: Vec<String> = (0..n)
        .map(|i| {
            let tenant = if i % 2 == 0 { "prj-a" } else { "prj-b" };
            push_event(
                &edge.events,
                &format!("n-{i}"),
                &complaint_from(&format!("p-{i}"), tenant),
            )
        })
        .collect();
    while p.holding() < HELD_MAX {
        assert_eq!(p.pass().await.unwrap().parked, 0);
    }
    for _ in 0..3 {
        let st = p.pass().await.unwrap();
        assert_eq!((st.received, st.parked), (0, 0), "{st:?}");
    }
    assert_eq!(p.holding(), HELD_MAX);
    for id in &ids[..HELD_MAX] {
        assert_eq!(edge.events.receives(id), Some(1), "{id}");
        assert_eq!(edge.events.visibility(id), Some(IN_HAND_SECS), "{id}");
    }
    for id in &ids[HELD_MAX..] {
        assert_eq!(edge.events.receives(id), Some(0), "{id}");
    }
    // The server answers again (each provider id is unknown to it): the receive resumes.
    flaky.set_down(false);
    assert!(p.pass().await.unwrap().received > 0);
}

/// Two projects whose events the server always fails on, while it answers everyone else: the
/// failures look like an outage (two keys), but the server answers a health check, so it isn't
/// one. The receive goes on, the two projects' excess is parked, and a third project's event is
/// applied within a few rounds.
#[tokio::test]
async fn two_failing_projects_are_not_an_outage() {
    let h = Harness::new().await;
    let edge = h.edge().await;
    send_ok(&edge, &h.secret, &["a@example.org"]).await;
    edge.worker.tick(now()).await.unwrap();
    let pid = edge.capture.captured()[0].provider_id.clone();
    let flaky = Flaky::new(h.policy.clone(), false, Some("p-stuck".into()));
    let p = poller(&edge.events, flaky.clone());
    for i in 0..HELD_MAX + 2 * CHUNK {
        let tenant = if i % 2 == 0 { "prj-a" } else { "prj-b" };
        push_event(
            &edge.events,
            &format!("n-stuck-{i}"),
            &complaint_from(&format!("p-stuck-{i}"), tenant),
        );
    }
    while p.holding() < HELD_MAX {
        p.pass().await.unwrap();
    }
    let q = push_event(&edge.events, "n-other", &complaint_from(&pid, "prj-other"));
    for _ in 0..6 {
        p.pass().await.unwrap();
        assert!(p.holding() <= HELD_MAX, "{} in hand", p.holding());
    }
    assert_eq!(edge.events.deleted(), vec![q]);
    assert_eq!(h.store.list_mail_suppressions(PROJECT).unwrap().len(), 1);
    assert!(flaky.healths.load(std::sync::atomic::Ordering::SeqCst) > 0);
    assert!(edge.events.dead().is_empty());
}

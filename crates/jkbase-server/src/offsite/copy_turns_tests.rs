//! Whose turn, whose place: the bookkeeping alone, a half-done copy being `()`.

use super::*;
use jkbase_control::store::ProjectState;

pub(super) fn project(id: &str, tenant: Option<&str>) -> Project {
    Project {
        id: id.into(),
        name: id.into(),
        tenant_id: tenant.map(Into::into),
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: Vec::new(),
        generation: None,
        offsite_backup: false,
    }
}

/// Projects `ids` of tenant `t`.
pub(super) fn of(t: &str, ids: &[&str]) -> Vec<Project> {
    ids.iter().map(|id| project(id, Some(t))).collect()
}

pub(super) fn t(id: &str) -> Owner {
    Owner::Tenant(id.into())
}

fn ids(ring: &Ring) -> Vec<Vec<&str>> {
    ring.iter()
        .map(|(_, todo)| todo.iter().map(String::as_str).collect())
        .collect()
}

/// The next round goes on after the owner served last and, for each owner, after the project
/// reached last. A project with no tenant is an owner of its own, never one with its namesake.
#[test]
fn rounds_resume_by_owner_then_by_project() {
    let mut turns = Turns::<()>::default();
    let mut projects = of("a", &["a2", "a1", "a3"]);
    projects.extend(of("b", &["b1"]));
    projects.extend([project("a", None), project("x", None)]);
    let ring = turns.begin(&projects);
    assert_eq!(
        ids(&ring),
        [vec!["a1", "a2", "a3"], vec!["b1"], vec!["a"], vec!["x"]]
    );
    assert!(turns.visit(&t("a")));
    turns.reach(&t("a"), "a2");
    let ring = turns.begin(&projects);
    assert_eq!(
        ids(&ring),
        [vec!["b1"], vec!["a"], vec!["x"], vec!["a3", "a1", "a2"]]
    );
}

/// An owner has one copy half done, and stands in the queue once: with a hundred big projects
/// it takes one place, and goes behind whoever queued meanwhile when that copy ends.
#[test]
fn an_owner_takes_one_place_and_queues_once() {
    let many: Vec<String> = (0..100).map(|i| format!("h{i:02}")).collect();
    let mut turns = Turns::<()>::default();
    let max = 1;
    assert!(turns.has_place(&t("h"), "h00", max));
    turns.keep(&t("h"), "h00", ());
    for p in &many[1..] {
        assert!(!turns.has_place(&t("h"), p, 100), "one an owner");
        turns.want_place(&t("h"), p);
    }
    turns.want_place(&t("v"), "v1");
    turns.want_place(&t("v"), "v1");
    turns.want_place(&t("w"), "w1");
    assert!(turns.waits(&t("v"), "v1", max) && turns.waits(&t("h"), "h01", max));

    assert_eq!(turns.take(&t("h"), "h01"), None, "another project's copy");
    assert_eq!(turns.take(&t("h"), "h00"), Some(()));
    turns.ended(&t("h"), "h00");
    assert!(!turns.has_place(&t("h"), "h01", max), "behind v and w now");
    assert!(!turns.has_place(&t("w"), "w1", max) && turns.has_place(&t("w"), "w1", 2));
    assert!(!turns.has_place(&t("new"), "n1", 3) && turns.has_place(&t("new"), "n1", 4));
    assert!(turns.has_place(&t("v"), "v1", max));
    turns.keep(&t("v"), "v1", ());
    assert_eq!(turns.half_done(), 1);
    turns.take(&t("v"), "v1");
    turns.ended(&t("v"), "v1");
    assert!(turns.has_place(&t("w"), "w1", max));
    turns.ended(&t("w"), "w1");
    // v queues again behind h; h takes its place, so when that copy ends it is behind v.
    turns.want_place(&t("v"), "v2");
    // Its own projects take the place in the order they asked, not the one that turns up.
    assert!(!turns.has_place(&t("h"), "h02", max) && turns.has_place(&t("h"), "h01", max));
    turns.keep(&t("h"), "h01", ());
    turns.take(&t("h"), "h01");
    turns.ended(&t("h"), "h01");
    assert!(!turns.has_place(&t("h"), "h02", max) && turns.has_place(&t("v"), "v2", max));
}

/// Projects deleted, or now another owner's, give up their place and their spot in the queue;
/// whoever waits next gets them.
#[test]
fn what_is_gone_or_changed_owner_holds_nothing() {
    let mut turns = Turns::<()>::default();
    turns.keep(&t("a"), "a1", ());
    turns.want_place(&t("a"), "a2");
    turns.want_place(&t("b"), "b1");
    turns.want_place(&t("c"), "c1");
    assert!(turns.waits(&t("c"), "c1", 1));

    // a1 is c's now, b1 is deleted; a2 still waits, and its owner has nothing half done.
    let mut projects = of("a", &["a2"]);
    projects.extend(of("b", &["b2"]));
    projects.extend(of("c", &["a1", "c1"]));
    turns.begin(&projects);
    assert_eq!(turns.half_done(), 0);
    assert_eq!(turns.take(&t("c"), "a1"), None, "not carried to c");
    assert!(turns.has_place(&t("c"), "c1", 1));
    assert!(!turns.has_place(&t("a"), "a2", 1), "a queued after c");
    assert!(turns.has_place(&t("a"), "a2", 2));

    turns.begin(&[]);
    assert!(turns.is_clear() && turns.reached.is_empty());
}

/// A turn that ran far over is paid for in turns sat out, unless nobody else had work.
#[test]
fn a_turn_that_ran_over_is_paid_back() {
    let (a, min) = (t("a"), Duration::from_secs(60));
    let mut turns = Turns::<()>::default();
    let visits = |turns: &mut Turns<()>| (0..5).map(|_| turns.visit(&a)).collect::<Vec<_>>();
    turns.charge(&a, 9 * min, 5 * min);
    assert_eq!(visits(&mut turns), [true; 5]);
    turns.charge(&a, 23 * min, 5 * min);
    assert_eq!(visits(&mut turns), [false, false, false, true, true]);
    turns.charge(&a, 23 * min, 5 * min);
    turns.idle();
    assert_eq!(visits(&mut turns), [true; 5]);
}

/// A copy dropped as overdue frees its place for whoever waits, its owner queueing at the back,
/// for the project dropped after its others; one still in time stays.
#[test]
fn an_overdue_copy_is_dropped_and_queues_at_the_back() {
    let mut turns = Turns::<u32>::default();
    turns.keep(&t("a"), "a1", 30);
    turns.keep(&t("b"), "b1", 10);
    turns.want_place(&t("a"), "a2");
    turns.want_place(&t("c"), "c1");
    assert_eq!(turns.drop_overdue(|age| *age > 30), []);
    let late = turns.drop_overdue(|age| *age >= 30);
    assert_eq!(late, [(t("a"), "a1".to_string(), 30)]);
    assert!(turns.job("a1").is_none() && turns.job("b1").is_some());
    assert!(turns.has_place(&t("c"), "c1", 2) && !turns.has_place(&t("a"), "a2", 2));
    assert!(turns.has_place(&t("a"), "a2", 3) && !turns.has_place(&t("a"), "a1", 3));
    assert!(turns.waits(&t("a"), "a1", 3), "in line all the same");
    // With nobody else waiting it may start again at once.
    let mut turns = Turns::<u32>::default();
    turns.keep(&t("a"), "a1", 30);
    turns.drop_overdue(|_| true);
    assert!(turns.has_place(&t("a"), "a1", 1));
}

/// A spot in the queue is for the first project in line alone: when that one ends without a
/// place, or is deleted, its owner goes to the back, however many more it has. Another of its
/// projects ending changes nothing.
#[test]
fn a_free_place_is_kept_for_one_project_not_for_its_owners_next() {
    let fresh = || {
        let mut turns = Turns::<()>::default();
        for (o, p) in [("a", "a1"), ("a", "a2"), ("b", "b1")] {
            turns.want_place(&t(o), p);
        }
        turns
    };
    let mut turns = fresh();
    turns.ended(&t("a"), "a0");
    assert!(turns.has_place(&t("a"), "a1", 1), "a0 wasn't in line");
    turns.ended(&t("a"), "a1");
    assert!(turns.has_place(&t("b"), "b1", 1) && !turns.has_place(&t("a"), "a2", 1));
    assert!(turns.has_place(&t("a"), "a2", 2), "behind b");

    let mut turns = fresh();
    let mut projects = of("a", &["a1"]);
    projects.extend(of("b", &["b1"]));
    turns.begin(&projects);
    assert!(turns.has_place(&t("a"), "a1", 1), "a2 wasn't first");
    let mut turns = fresh();
    let mut projects = of("a", &["a2"]);
    projects.extend(of("b", &["b1"]));
    turns.begin(&projects);
    assert!(turns.has_place(&t("b"), "b1", 1) && turns.has_place(&t("a"), "a2", 2));
}

/// Every other turn starts with the project that holds the place, or may take it, and the ones
/// between end with it; with no other project every turn is its.
#[test]
fn every_other_turn_starts_with_the_big_copy() {
    let mut turns = Turns::<()>::default();
    let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<VecDeque<_>>();
    let mut todo = ids(&["a1", "a2", "a3"]);
    assert_eq!(turns.start(&t("a"), &mut todo, 1), None, "none is big");
    turns.want_place(&t("a"), "a2");
    assert_eq!(turns.start(&t("a"), &mut todo, 0), None, "no place free");
    assert_eq!(todo, ids(&["a1", "a2", "a3"]));
    let big = Some("a2".to_string());
    for held in [false, true] {
        if held {
            turns.keep(&t("a"), "a2", ());
        }
        let mut todo = ids(&["a1", "a2", "a3"]);
        assert_eq!(turns.start(&t("a"), &mut todo, 1), big);
        assert_eq!(todo, ids(&["a2", "a1", "a3"]), "held: {held}");
        assert_eq!(turns.start(&t("a"), &mut todo, 1), big);
        assert_eq!(todo, ids(&["a1", "a3", "a2"]), "held: {held}");
    }
    for _ in 0..2 {
        assert_eq!(turns.start(&t("a"), &mut ids(&["a2"]), 1), big);
    }
    // Not to try this round, or nothing left to: nothing moves.
    assert_eq!(turns.start(&t("a"), &mut ids(&["a1"]), 1), None);
    assert_eq!(turns.start(&t("a"), &mut VecDeque::new(), 1), None);
}

/// Owners a place is free for, and only those, come back into a round where their turn would
/// have been, once, with the one project in line.
#[test]
fn whoever_a_place_is_free_for_rejoins_in_its_turn() {
    let mut projects = of("a", &["a1"]);
    for o in ["b", "c", "d"] {
        projects.extend(of(o, &[&format!("{o}1"), &format!("{o}2")]));
    }
    let mut turns = Turns::<()>::default();
    let mut ring = turns.begin(&projects);
    // a, b and c had their turns; b and c found one too big and have nothing else left.
    for o in ["a", "b", "c"] {
        let (owner, todo) = ring.pop_front().unwrap();
        assert!(turns.visit(&owner));
        if o == "a" {
            ring.push_back((owner, todo));
        } else {
            turns.want_place(&owner, &format!("{o}1"));
        }
    }
    turns.want_place(&t("d"), "d1");
    turns.rejoin(&mut ring, 0);
    assert_eq!(ids(&ring), [vec!["d1", "d2"], vec!["a1"]]);
    for _ in 0..2 {
        turns.rejoin(&mut ring, 1);
        assert_eq!(ids(&ring), [vec!["d1", "d2"], vec!["a1"], vec!["b1"]]);
    }
    turns.rejoin(&mut ring, 9);
    let all = [vec!["d1", "d2"], vec!["a1"], vec!["b1"], vec!["c1"]];
    assert_eq!(ids(&ring), all);
    // Before an owner that had its turn after it, not at the end.
    let mut turns = Turns::<()>::default();
    let mut ring = turns.begin(&projects);
    ring.pop_front();
    turns.visit(&t("a"));
    turns.want_place(&t("a"), "a1");
    let b = ring.pop_front().unwrap();
    turns.visit(&b.0);
    ring.push_back(b);
    turns.rejoin(&mut ring, 1);
    let firsts: Vec<&str> = ids(&ring).iter().map(|todo| todo[0]).collect();
    assert_eq!(firsts, ["c1", "d1", "a1", "b1"]);
    // In the round, but past that project.
    let mut turns = Turns::<()>::default();
    let mut ring = turns.begin(&projects[1..]);
    turns.want_place(&t("b"), "b1");
    ring[0].1.pop_front();
    turns.rejoin(&mut ring, 9);
    assert_eq!(ids(&ring)[0], ["b2", "b1"]);
}

/// Projects owed a whole turn start their owner's next rounds, longest owed first, until they
/// had one; the others go on in their order, and no other owner's turn moves.
#[test]
fn a_project_owed_a_whole_turn_starts_its_owners_next() {
    let projects = [of("a", &["a1", "a2", "a3", "a4"]), of("b", &["b1"])].concat();
    let mut turns = Turns::<()>::default();
    turns.reach(&t("a"), "a3");
    turns.owe_whole(&t("a"), "a3");
    turns.owe_whole(&t("a"), "a2");
    turns.owe_whole(&t("a"), "a3");
    assert_eq!(
        ids(&turns.begin(&projects)),
        [vec!["a3", "a2", "a4", "a1"], vec!["b1"]]
    );
    assert!(turns.is_owed_whole(&t("a"), "a3") && !turns.is_owed_whole(&t("b"), "a3"));
    turns.had_whole(&t("a"), "a3");
    turns.had_whole(&t("a"), "a1");
    assert_eq!(ids(&turns.begin(&projects))[0], ["a2", "a4", "a1", "a3"]);

    // Deleted, or now another's: nothing is owed it, nor its new owner.
    let moved = [of("a", &["a1", "a3"]), of("b", &["a2", "b1"])].concat();
    assert_eq!(
        ids(&turns.begin(&moved)),
        [vec!["a1", "a3"], vec!["a2", "b1"]]
    );
    assert!(turns.whole.is_empty());
}

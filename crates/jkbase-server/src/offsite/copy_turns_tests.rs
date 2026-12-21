//! Whose turn, whose place: the bookkeeping alone, a half-done copy being `()`.

use super::*;
use jkbase_control::store::ProjectState;

fn project(id: &str, tenant: Option<&str>) -> Project {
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
fn of(t: &str, ids: &[&str]) -> Vec<Project> {
    ids.iter().map(|id| project(id, Some(t))).collect()
}

fn t(id: &str) -> Owner {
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

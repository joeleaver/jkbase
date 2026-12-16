//! The schedule alone, on a fixed clock: shares, turn order, rests and the server gate.

use super::*;

const T0: u64 = 1_000;

fn key(id: &str, project: &str) -> CopyKey {
    CopyKey {
        in_id: id.into(),
        project: project.into(),
        recipient: format!("x@{project}.example"),
    }
}

/// `n` due copies for each `(tenant, project)`.
fn spooled(projects: &[(&str, &str)], n: usize) -> Vec<(CopyKey, String, u64)> {
    let mut out = Vec::new();
    for (t, p) in projects {
        for i in 0..n {
            out.push((key(&format!("in_{p}{i:02}"), p), unit_of(p, t), T0));
        }
    }
    out
}

fn drain(s: &mut Schedule, now: Instant) -> Vec<Claim> {
    std::iter::from_fn(|| s.pick(now, T0)).collect()
}

fn deferred() -> Outcome {
    Outcome::requeue(T0, Duration::ZERO, Server::Answered)
}

/// However many projects a tenant has, it holds at most its share; the rest is left to others.
#[test]
fn a_tenant_holds_at_most_its_share() {
    let now = Instant::now();
    let mut s = Schedule::default();
    let mut copies = spooled(&[("a", "a1"), ("a", "a2"), ("a", "a3"), ("a", "a4")], 10);
    copies.extend(spooled(&[("b", "b1")], 1));
    s.rebuild(copies, now);
    let claims = drain(&mut s, now);
    let of = |t: &str| claims.iter().filter(|c| c.unit == unit_of("", t)).count();
    assert_eq!((of("a"), of("b")), (PER_TENANT, 1));
}

/// Slots go to the tenant served longest ago, never in spool order: tenants that fill every slot
/// go behind one that just arrived, at the very next release.
#[test]
fn the_least_recently_served_tenant_goes_next() {
    let now = Instant::now();
    let mut s = Schedule::default();
    let hostile: Vec<(String, String)> = (0..6)
        .map(|i| (format!("h{i}"), format!("hp{i}")))
        .collect();
    let refs: Vec<(&str, &str)> = hostile
        .iter()
        .map(|(t, p)| (t.as_str(), p.as_str()))
        .collect();
    s.rebuild(spooled(&refs, 20), now);
    let claims = drain(&mut s, now);
    assert_eq!(claims.len(), CONCURRENCY);
    // The victim's mail arrives while every slot is taken.
    let mut copies = spooled(&refs, 20);
    copies.push((key("in_00", "victim"), unit_of("victim", "v"), T0));
    s.rebuild(copies, now);
    assert!(s.pick(now, T0).is_none(), "no slot free");
    s.finish(&claims[0], deferred(), now);
    let next = s.pick(now, T0).expect("the released slot");
    assert_eq!(next.key.project, "victim");
}

/// A try that held its slot and came to nothing rests its project; others go meanwhile.
#[test]
fn a_rested_project_waits_and_says_when() {
    let now = Instant::now();
    let mut s = Schedule::default();
    s.rebuild(spooled(&[("a", "slow"), ("b", "other")], 3), now);
    let c = s.pick(now, T0).unwrap();
    let slow = if c.key.project == "slow" {
        c
    } else {
        s.pick(now, T0).unwrap()
    };
    assert_eq!(slow.key.project, "slow");
    s.finish(
        &slow,
        Outcome::requeue(T0, Duration::from_secs(60), Server::Answered),
        now,
    );
    let rest: Vec<String> = drain(&mut s, now)
        .into_iter()
        .map(|c| c.key.project)
        .collect();
    assert!(!rest.iter().any(|p| p == "slow"), "{rest:?}");
    let later = now + Duration::from_secs(60);
    assert_eq!(s.next_start(now, T0), Some(later));
    assert!(s.pick(later, T0).is_some_and(|c| c.key.project == "slow"));
}

/// A fast "server unavailable" closes the gate: nothing for the wait, then one probe at a time,
/// each failed probe doubling the wait; any answer opens it.
#[test]
fn the_server_gate_lets_one_probe_through() {
    let now = Instant::now();
    let mut s = Schedule::default();
    let projects: Vec<String> = (0..10).map(|i| format!("p{i}")).collect();
    let refs: Vec<(&str, &str)> = projects.iter().map(|p| ("", p.as_str())).collect();
    s.rebuild(spooled(&refs, 5), now);
    let first = drain(&mut s, now);
    let down = |at| Outcome::requeue(at, SERVER_REST, Server::Down);
    s.finish(&first[0], down(T0), now);
    // The other seven were in flight already: no new evidence, no longer wait.
    for c in &first[1..] {
        s.finish(c, down(T0), now);
    }
    assert!(s.pick(now, T0).is_none(), "gate closed");
    let t1 = now + GATE_BASE;
    assert_eq!(s.next_start(now, T0), Some(t1));
    let probe = s.pick(t1, T0).expect("one probe");
    assert!(s.pick(t1, T0).is_none(), "only one");
    s.finish(&probe, down(T0), t1);
    assert!(s.pick(t1 + GATE_BASE, T0).is_none(), "the wait doubled");
    let t2 = t1 + GATE_BASE * 2;
    let probe = s.pick(t2, T0).expect("next probe");
    s.finish(&probe, Outcome::settled(Server::Answered), t2);
    // Open again: once the tenants that met the outage have rested, every slot fills.
    assert_eq!(drain(&mut s, t2 + SERVER_REST).len(), CONCURRENCY);
}

/// A dropped message takes its queued copies with it.
#[test]
fn a_dropped_message_leaves_the_queue() {
    let now = Instant::now();
    let mut s = Schedule::default();
    let copies = ["a", "b", "c"]
        .iter()
        .map(|p| (key("in_01", p), unit_of(p, ""), T0))
        .collect();
    s.rebuild(copies, now);
    let c = s.pick(now, T0).unwrap();
    s.finish(&c, Outcome::dropped(), now);
    assert_eq!(s.queued(), 0);
    assert!(s.flight.is_empty() && s.per_unit.is_empty());
}

/// Tenants whose apps take a minute and then answer fine earn no rest; they must still not
/// starve a tenant whose app answers at once. Ranked by slot time, its burst of 20 goes through
/// at the first releases; ranked by turns it got about one release in five (over a minute).
#[test]
fn slow_successes_cant_starve_a_quick_burst() {
    let t0 = Instant::now();
    let mut s = Schedule::default();
    let hostile: Vec<(String, String)> = (0..4)
        .map(|i| (format!("h{i}"), format!("hp{i}")))
        .collect();
    let refs: Vec<(&str, &str)> = hostile
        .iter()
        .map(|(t, p)| (t.as_str(), p.as_str()))
        .collect();
    // The hostile tenants have been at it a while: every slot held, releases staggered.
    s.rebuild(spooled(&refs, 200), t0);
    let mut flight: Vec<(Instant, Claim)> = drain(&mut s, t0)
        .into_iter()
        .enumerate()
        .map(|(i, c)| (t0 + Duration::from_millis(7_500 * (i as u64 + 1)), c))
        .collect();
    assert_eq!(flight.len(), CONCURRENCY);
    let mut copies = spooled(&refs, 200);
    copies.extend(spooled(&[("v", "victim")], 20));
    s.rebuild(copies, t0);
    let (mut done, mut now) = (0, t0);
    while done < 20 && now < t0 + Duration::from_secs(600) {
        flight.sort_by_key(|(end, _)| *end);
        let (end, claim) = flight.remove(0);
        now = end;
        if claim.key.project == "victim" {
            done += 1;
        }
        s.finish(&claim, Outcome::settled(Server::Answered), now);
        for c in std::iter::from_fn(|| s.pick(now, T0)) {
            let took = if c.key.project == "victim" {
                100
            } else {
                60_000
            };
            flight.push((now + Duration::from_millis(took), c));
        }
    }
    assert_eq!(done, 20);
    let took = now - t0;
    assert!(took < Duration::from_secs(20), "the burst took {took:?}");
}

/// Slot time fades: a tenant that held slots an hour ago is no longer behind one that didn't.
#[test]
fn used_slot_time_decays() {
    let u = Usage {
        secs: 600.0,
        at: Instant::now(),
    };
    let later = u.at + USAGE_HALF_LIFE;
    assert!((u.at(later) - 300.0).abs() < 1e-6);
    assert!(u.at(u.at + USAGE_HALF_LIFE * 12) < 0.2);
}

/// The rest is the tenant's: a tenant whose app hung can't dodge it by mailing its other
/// projects, while another tenant goes on.
#[test]
fn a_rest_covers_every_project_of_the_tenant() {
    let now = Instant::now();
    let mut s = Schedule::default();
    s.rebuild(spooled(&[("a", "a1")], 1), now);
    let c = s.pick(now, T0).unwrap();
    s.finish(
        &c,
        Outcome::requeue(T0, Duration::from_secs(60), Server::Answered),
        now,
    );
    s.rebuild(spooled(&[("a", "a1"), ("a", "a2"), ("b", "b1")], 2), now);
    let started: Vec<String> = drain(&mut s, now)
        .into_iter()
        .map(|c| c.key.project)
        .collect();
    assert!(started.iter().all(|p| p == "b1"), "{started:?}");
    assert!(!started.is_empty());
}

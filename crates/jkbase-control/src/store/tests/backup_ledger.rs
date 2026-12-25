use super::*;

const DAY: u64 = 86_400;
/// A fixed "now" well past the epoch, on a day boundary plus some hours.
const NOW: u64 = 20_000 * DAY + 3_600;

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

fn generation(store: &Store, id: &str) -> String {
    store.project_generation(id).unwrap().unwrap()
}

/// A project of `tenant` with a quota of `bytes` and `objects` (so a limit of twice that).
fn quota_project(s: &Store, id: &str, tenant: &str, bytes: u64, objects: u64) {
    project(s, id, tenant);
    set_limits(s, id, bytes, objects);
}

fn set_limits(s: &Store, id: &str, bytes: u64, objects: u64) {
    s.set_quota(
        id,
        &QuotaLimits {
            storage_bytes_max: bytes,
            max_objects: objects,
            ..DEFAULT_QUOTA
        },
    )
    .unwrap();
}

fn tenantless(s: &Store, id: &str) {
    s.create_project(&Project {
        id: id.into(),
        name: id.into(),
        tenant_id: None,
        current_version: None,
        state: ProjectState::Stopped,
        vm_ip: None,
        domains: vec![],
        generation: None,
        offsite_backup: false,
    })
    .unwrap();
}

fn entry(file_id: &str, bytes: u64, sent_unix: u64) -> TailEntry<'_> {
    TailEntry {
        file_id,
        bytes,
        sent_unix,
    }
}

fn u(bytes: u64, files: u64) -> Usage {
    Usage { bytes, files }
}

const T: LedgerOwner<'static> = LedgerOwner::Tenant("t");

#[test]
fn a_replayed_outbox_counts_each_file_once() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let batch = [entry("s1", 10, NOW - DAY), entry("s2", 5, NOW)];
    assert_eq!(
        s.add_backup_tail("alpha", &g, &batch, NOW).unwrap(),
        Some(2)
    );
    assert_eq!(
        s.add_backup_tail("alpha", &g, &batch, NOW).unwrap(),
        Some(0)
    );
    assert_eq!(
        s.add_backup_tail("alpha", &g, &batch[..1], NOW).unwrap(),
        Some(0)
    );
    assert_eq!(s.backup_usage(T, NOW).unwrap().tail, u(15, 2));

    // Another incarnation's outbox is refused whole, never charged twice.
    assert_eq!(
        s.add_backup_tail("alpha", "other", &[entry("s3", 1, NOW)], NOW)
            .unwrap(),
        None
    );
    assert_eq!(
        s.add_backup_tail("nobody", &g, &[entry("s3", 1, NOW)], NOW)
            .unwrap(),
        None
    );
    // Hostile ids can't forge another key.
    assert!(
        s.add_backup_tail("alpha", &g, &[entry("a\0b", 1, NOW)], NOW)
            .is_err()
    );
    assert_eq!(s.backup_usage(T, NOW).unwrap().tail, u(15, 2));
}

#[test]
fn a_resent_segment_counts_each_of_its_files() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    // Segment "seg7" sent twice (a resend after a crash): two files, both locked off-host.
    let files = [entry("seg7.f1", 10, NOW - DAY), entry("seg7.f2", 10, NOW)];
    assert_eq!(
        s.add_backup_tail("alpha", &g, &files, NOW).unwrap(),
        Some(2)
    );
    assert_eq!(
        s.add_backup_tail("alpha", &g, &files[1..], NOW).unwrap(),
        Some(0)
    );
    assert_eq!(s.backup_usage(T, NOW).unwrap().tail, u(20, 2));
}

#[test]
fn named_totals_follow_the_index_and_refuse_a_stale_generation() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    assert_eq!(s.set_backup_named("alpha", &g, 100, 4).unwrap(), Some(true));
    assert_eq!(
        s.set_backup_named("alpha", &g, 100, 4).unwrap(),
        Some(false)
    );
    assert_eq!(s.set_backup_named("alpha", &g, 60, 3).unwrap(), Some(true));
    assert_eq!(
        s.set_backup_named("alpha", "stale", 1_000, 1).unwrap(),
        None
    );
    assert_eq!(s.set_backup_named("nobody", &g, 1_000, 1).unwrap(), None);
    assert_eq!(s.backup_usage(T, NOW).unwrap().named, u(60, 3));
}

/// The named total and the booking move in one transaction or not at all: a stale generation, or a
/// commit that fails, leaves both.
#[test]
fn a_settled_send_moves_its_booking_into_the_named_total_at_once() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 1_000, 100);
    let g = generation(&s, "alpha");
    for bytes in [30, 12] {
        let booked = s.reserve_backup(T, bytes, 1, NOW).unwrap();
        assert_eq!(booked, Reserve::Granted);
    }
    let settle = |g: &str| s.settle_backup_send(("alpha", g), Some(u(30, 1)), T, u(30, 1), NOW);
    let now = || {
        let usage = s.backup_usage(T, NOW).unwrap();
        (usage.named, usage.reserved)
    };

    assert_eq!(settle("stale").unwrap(), None);
    assert_eq!(now(), (u(0, 0), u(42, 2)));
    s.set_commit_hook(|| false);
    assert!(settle(&g).is_err());
    s.set_commit_hook(|| true);
    assert_eq!(now(), (u(0, 0), u(42, 2)));

    assert_eq!(settle(&g).unwrap(), Some(true));
    assert_eq!(now(), (u(30, 1), u(12, 1)), "the other's booking stays");

    // The index's total can't be taken over yet: what is counted neither falls nor grows.
    let unknown = |g: &str| s.settle_backup_send(("alpha", g), None, T, u(12, 1), NOW);
    assert_eq!(unknown("stale").unwrap(), None);
    assert_eq!(now(), (u(30, 1), u(12, 1)));
    assert_eq!(unknown(&g).unwrap(), Some(true));
    assert_eq!(now(), (u(42, 2), u(0, 0)));
}

/// Settled so after the project's delete, it is in the tail, on top of what the delete moved there.
#[test]
fn a_send_settled_without_a_total_after_a_delete_reaches_the_tail() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 1_000, 100);
    let g = generation(&s, "alpha");
    s.set_backup_named("alpha", &g, 300, 7).unwrap();
    let booked = s.reserve_backup(T, 12, 1, NOW).unwrap();
    assert_eq!(booked, Reserve::Granted);
    s.tombstone_project("alpha").unwrap().unwrap();
    let settled = s.settle_backup_send(("alpha", &g), None, T, u(12, 1), NOW);
    assert_eq!(settled.unwrap(), Some(true));
    let usage = s.backup_usage(T, NOW).unwrap();
    assert_eq!((usage.tail, usage.reserved), (u(312, 8), u(0, 0)));
}

#[test]
fn delete_and_recreate_never_resets_the_ledger() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 1_000, 100);
    let g = generation(&s, "alpha");
    s.set_backup_named("alpha", &g, 300, 7).unwrap();
    s.add_backup_tail("alpha", &g, &[entry("s1", 50, NOW)], NOW)
        .unwrap();

    s.tombstone_project("alpha").unwrap().unwrap();
    let after = s.backup_usage(T, NOW).unwrap();
    assert_eq!(after.named, u(0, 0));
    assert_eq!(after.tail, u(350, 8), "named moved into the tail");
    assert_eq!(after.limit, u(0, 0), "a deleted project adds no room");
    // While its cleanup is pending the deleted incarnation still counts (P0-LED-2): a lower
    // named total changes nothing, a higher one (a version named as the delete began) tops
    // the tail up by the excess, once; a file cut mid-send reaches the tail by its id.
    assert_eq!(s.set_backup_named("alpha", &g, 1, 1).unwrap(), Some(false));
    assert_eq!(s.set_backup_named("alpha", &g, 320, 7).unwrap(), Some(true));
    assert_eq!(
        s.set_backup_named("alpha", &g, 320, 7).unwrap(),
        Some(false)
    );
    assert_eq!(
        s.add_backup_tail("alpha", &g, &[entry("cut", 30, NOW)], NOW)
            .unwrap(),
        Some(1)
    );
    assert_eq!(s.backup_usage(T, NOW).unwrap().tail, u(400, 9));
    assert_eq!(
        s.backup_usage(T, NOW).unwrap().named,
        u(0, 0),
        "never revived"
    );
    assert_eq!(
        s.set_backup_named("alpha", "other", 1_000, 1).unwrap(),
        None
    );

    s.clear_project_tombstone("alpha").unwrap();
    quota_project(&s, "alpha", "t", 1_000, 100);
    let g2 = generation(&s, "alpha");
    let fresh = s.backup_usage(T, NOW).unwrap();
    assert_eq!(fresh.tail, u(400, 9), "the recreated project inherits it");
    assert_eq!(fresh.limit, u(2_000, 200));
    // Once cleared, the old generation's outbox is refused; the new one's file ids are its own.
    assert_eq!(
        s.add_backup_tail("alpha", &g, &[entry("s2", 9, NOW)], NOW)
            .unwrap(),
        None
    );
    assert_eq!(
        s.add_backup_tail("alpha", &g2, &[entry("s1", 9, NOW)], NOW)
            .unwrap(),
        Some(1)
    );

    // The plain row delete moves it too.
    s.set_backup_named("alpha", &g2, 40, 2).unwrap();
    assert!(s.delete_project("alpha").unwrap());
    assert_eq!(s.backup_usage(T, NOW).unwrap().tail, u(449, 12));
}

#[test]
fn the_limit_spans_every_project_of_the_tenant() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 100, 10);
    quota_project(&s, "beta", "t", 50, 5);
    quota_project(&s, "other", "u", 10_000, 10_000);
    s.set_backup_named("alpha", &generation(&s, "alpha"), 200, 10)
        .unwrap();
    s.set_backup_named("beta", &generation(&s, "beta"), 50, 10)
        .unwrap();
    let usage = s.backup_usage(T, NOW).unwrap();
    assert_eq!(usage.limit, u(300, 30));
    assert_eq!(usage.used(), u(250, 20));

    assert_eq!(s.reserve_backup(T, 50, 1, NOW).unwrap(), Reserve::Granted);
    assert_eq!(s.reserve_backup(T, 1, 1, NOW).unwrap(), Reserve::Refused);
    assert_eq!(s.backup_usage(T, NOW).unwrap().reserved, u(50, 1));
    s.release_backup(T, 50, 1, NOW).unwrap();
    assert_eq!(s.backup_usage(T, NOW).unwrap().reserved, u(0, 0));
    // The object-count dimension binds on its own: tiny files can't overwrite forever.
    assert_eq!(s.reserve_backup(T, 0, 11, NOW).unwrap(), Reserve::Refused);
    assert_eq!(s.reserve_backup(T, 0, 10, NOW).unwrap(), Reserve::Granted);
    // Another tenant is untouched by all of it.
    let other = LedgerOwner::Tenant("u");
    assert_eq!(
        s.reserve_backup(other, 1_000, 1, NOW).unwrap(),
        Reserve::Granted
    );

    // A tenantless project is its own owner, apart from any tenant named like it.
    tenantless(&s, "solo");
    set_limits(&s, "solo", 5, 5);
    let solo = LedgerOwner::Project("solo");
    assert_eq!(s.backup_usage(solo, NOW).unwrap().limit, u(10, 10));
    assert_eq!(
        s.reserve_backup(solo, 11, 1, NOW).unwrap(),
        Reserve::Refused
    );
    assert_eq!(
        s.backup_usage(LedgerOwner::Tenant("solo"), NOW)
            .unwrap()
            .limit,
        u(0, 0)
    );
}

/// Every transition the operator wasn't told of, now told.
fn told(s: &Store) -> Vec<LimitNotice> {
    let (keys, notices): (Vec<_>, Vec<_>) = s.backup_alerts().unwrap().into_iter().unzip();
    s.backup_alerted(&keys).unwrap();
    notices
}

/// The (from, to) of each.
fn levels(s: &Store) -> Vec<(LimitLevel, LimitLevel)> {
    told(s)
        .into_iter()
        .map(|n| {
            assert_eq!(n.owner, BackupOwner::Tenant("t".into()));
            (n.from, n.to)
        })
        .collect()
}

/// A booking for several files is all or nothing, and one that doesn't fit is no refused send: the
/// first of them may fit alone.
#[test]
fn a_booking_for_a_group_that_does_not_fit_writes_nothing() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 50, 5);
    let before = s.backup_usage(T, NOW).unwrap();
    for ask in [u(101, 2), u(10, 11)] {
        let booked = s.reserve_backup_together(T, ask, NOW).unwrap();
        assert_eq!(booked, Reserve::Refused);
        assert_eq!(s.backup_usage(T, NOW).unwrap(), before);
    }
    assert!(s.drain_backup_notices(9).unwrap().is_empty());
    let booked = s.reserve_backup_together(T, u(100, 10), NOW).unwrap();
    assert_eq!(booked, Reserve::Granted);
    assert_eq!(s.backup_usage(T, NOW).unwrap().reserved, u(100, 10));
}

/// One send of alpha's, booked, landed or failed, and its booking given back.
fn send(s: &Store, bytes: u64, files: u64, lands: bool, now: u64) {
    let named = s.backup_usage(T, now).unwrap().named;
    assert_eq!(
        s.reserve_backup(T, bytes, files, now).unwrap(),
        Reserve::Granted
    );
    if lands {
        let (b, f) = (named.bytes + bytes, named.files + files);
        s.set_backup_named("alpha", &generation(s, "alpha"), b, f)
            .unwrap();
    }
    s.release_backup(T, bytes, files, now).unwrap();
}

#[test]
fn each_level_transition_fires_once() {
    use LimitLevel::{Full, Ok as Under, Warn};
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 500, 1_000);
    let g = generation(&s, "alpha");
    send(&s, 700, 1, true, NOW);
    assert!(levels(&s).is_empty());
    send(&s, 100, 1, true, NOW);
    send(&s, 10, 1, true, NOW);
    assert_eq!(levels(&s), [(Under, Warn)]);
    // A send that doesn't fit is recorded, not reported as full: 810 of 1000 is 80%.
    assert_eq!(s.reserve_backup(T, 200, 1, NOW).unwrap(), Reserve::Refused);
    assert!(levels(&s).is_empty());
    let state = s.backup_usage(T, NOW).unwrap().state;
    assert_eq!((state.level, state.last_refused), (Warn, NOW));
    send(&s, 190, 1, true, NOW);
    assert_eq!(levels(&s), [(Warn, Full)]);
    let state = s.backup_usage(T, NOW + 1).unwrap().state;
    assert_eq!((state.level, state.since), (Full, NOW));

    // Hovering just under a threshold doesn't flap back down.
    s.set_backup_named("alpha", &g, 960, 4).unwrap();
    send(&s, 0, 0, true, NOW);
    assert!(levels(&s).is_empty(), "960 stays at 100%");
    s.set_backup_named("alpha", &g, 760, 4).unwrap();
    send(&s, 0, 0, true, NOW);
    assert_eq!(levels(&s), [(Full, Warn)]);
    send(&s, 0, 0, true, NOW);
    assert!(levels(&s).is_empty(), "760 stays at 80%");
    // Down the other way, once.
    s.set_backup_named("alpha", &g, 0, 0).unwrap();
    send(&s, 1, 1, true, NOW);
    send(&s, 1, 1, true, NOW);
    assert_eq!(levels(&s), [(Warn, Under)]);
    assert!(
        s.drain_backup_notices(100).unwrap().is_empty(),
        "back at ok"
    );
    // Straight from ok to full.
    send(&s, 998, 1, true, NOW);
    let n = told(&s);
    assert_eq!((n[0].from, n[0].to), (Under, Full));
    assert_eq!((n[0].used, n[0].limit), (u(1_000, 3), u(1_000, 2_000)));
    assert!(told(&s).is_empty());
}

/// Copies expire while nothing is sent, and the next send takes all the room again: at the
/// limit anew, so told anew.
#[test]
fn room_that_came_and_went_between_two_sends_is_told() {
    use LimitLevel::{Full, Ok as Under};
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 500, 1_000);
    send(&s, 1_000, 1, true, NOW);
    assert_eq!(levels(&s), [(Under, Full)]);
    s.set_backup_named("alpha", &generation(&s, "alpha"), 100, 1)
        .unwrap();
    let later = NOW + 40 * DAY;
    send(&s, 900, 1, true, later);
    assert_eq!(levels(&s), [(Full, Under), (Under, Full)]);
    assert_eq!(s.backup_usage(T, later).unwrap().state.since, later);
}

/// A send that would fill the limit and fails, round after round, moves the level neither up
/// nor, once it is reached, down.
#[test]
fn a_send_that_fails_at_the_limit_is_no_transition() {
    use LimitLevel::{Full, Ok as Under};
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 500, 1_000);
    for i in 0..4 {
        send(&s, 1_000, 1, false, NOW + i);
    }
    assert!(levels(&s).is_empty());
    send(&s, 1_000, 1, true, NOW);
    assert_eq!(levels(&s), [(Under, Full)]);
    for i in 0..4 {
        send(&s, 0, 1, false, NOW + i);
        let ask = s.reserve_backup(T, 1, 1, NOW + i).unwrap();
        assert_eq!(ask, Reserve::Refused);
    }
    assert!(levels(&s).is_empty());
}

/// Full is said of usage now, not of the level: from the last byte or file on, and no longer
/// once one fits. A big file can be refused well before.
#[test]
fn full_is_when_no_file_fits() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 500, 5);
    let g = generation(&s, "alpha");
    let usage = |bytes, files| {
        s.set_backup_named("alpha", &g, bytes, files).unwrap();
        s.backup_usage(T, NOW).unwrap()
    };
    for (bytes, files, full) in [
        (0, 0, false),
        (999, 9, false),
        (1_000, 9, true),
        (999, 10, true),
        (1_200, 1, true),
    ] {
        assert_eq!(usage(bytes, files).is_full(), full, "{bytes} {files}");
    }
    let u = usage(800, 1);
    assert!(!u.refuses(200) && u.refuses(201));
    assert!(usage(0, 10).refuses(0), "an empty one is a file too");
}

#[test]
fn a_big_send_refused_between_granted_ones_queues_no_notice() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 500, 1_000);
    s.set_backup_named("alpha", &generation(&s, "alpha"), 600, 10)
        .unwrap(); // 60%
    for i in 0..5 {
        // The nightly all-or-nothing copy doesn't fit; the hourly sends do.
        let night = NOW + i * DAY;
        assert_eq!(
            s.reserve_backup(T, 500, 1, night).unwrap(),
            Reserve::Refused
        );
        assert_eq!(
            s.reserve_backup(T, 10, 1, night + 1).unwrap(),
            Reserve::Granted
        );
        s.release_backup(T, 10, 1, night + 1).unwrap();
        let state = s.backup_usage(T, night + 2).unwrap().state;
        assert_eq!((state.level, state.last_refused), (LimitLevel::Ok, night));
    }
    assert!(levels(&s).is_empty());
}

/// Every transition is told the operator, in order, and again after a crash before it was
/// marked; its owner is owed one notice however many there were, and none if it is back where
/// it was. All of it survives a restart, and nothing is taken for the owner unlogged.
#[test]
fn an_owner_is_owed_at_most_one_notice() {
    let dir = tempfile::tempdir().unwrap();
    let open = || Store::open(&dir.path().join("c.redb")).unwrap();
    let mut s = open();
    quota_project(&s, "alpha", "t", 50, 1_000);
    quota_project(&s, "beta", "u", 50, 1_000);
    let other = LedgerOwner::Tenant("u");
    let to = |s: &Store, owner, want: u64| {
        let id = if owner == T { "alpha" } else { "beta" };
        s.set_backup_named(id, &generation(s, id), want, 1).unwrap();
        s.release_backup(owner, 0, 0, NOW).unwrap();
    };
    use LimitLevel::{Full, Ok as Under, Warn};
    for _ in 0..3 {
        to(&s, T, 100);
        to(&s, T, 0);
    }
    to(&s, T, 85);
    to(&s, other, 100);
    drop(s);
    s = open();
    let alerts = s.backup_alerts().unwrap();
    let steps: Vec<_> = alerts.iter().map(|(_, n)| (n.from, n.to)).collect();
    let up_down = [(Under, Full), (Full, Under)];
    let want = [
        &up_down[..],
        &up_down,
        &up_down,
        &[(Under, Warn), (Under, Full)],
    ]
    .concat();
    assert_eq!(steps, want);
    assert!(
        s.drain_backup_notices(9).unwrap().is_empty(),
        "not logged yet"
    );
    assert_eq!(s.backup_alerts().unwrap(), alerts, "nor marked");
    let keys: Vec<String> = alerts.into_iter().map(|(k, _)| k).collect();
    s.backup_alerted(&keys).unwrap();
    s.backup_alerted(&keys).unwrap();
    assert!(s.backup_alerts().unwrap().is_empty());

    // Undelivered, the next one joins it.
    to(&s, T, 100);
    assert_eq!(levels(&s), [(Warn, Full)]);
    drop(s);
    s = open();
    assert!(s.backup_alerts().unwrap().is_empty());
    assert!(s.drain_backup_notices(0).unwrap().is_empty());
    let first = s.drain_backup_notices(1).unwrap();
    assert_eq!(first[0].owner, BackupOwner::Tenant("u".into()));
    let second = s.drain_backup_notices(9).unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!((second[0].from, second[0].to), (Under, Full));
    assert_eq!(second[0].used, u(100, 1));
    assert!(s.drain_backup_notices(9).unwrap().is_empty());
}

/// The share used is the fuller dimension's; with no limit at all nothing fits.
#[test]
fn the_share_used_is_the_fuller_of_bytes_and_files() {
    let (s, _d) = store();
    let percent = || s.backup_usage(T, NOW).unwrap().percent();
    assert_eq!(percent(), 0, "no project, nothing sent");
    quota_project(&s, "alpha", "t", 500, 50);
    assert_eq!(s.reserve_backup(T, 799, 10, NOW).unwrap(), Reserve::Granted);
    assert_eq!(percent(), 79);
    assert_eq!(s.reserve_backup(T, 0, 80, NOW).unwrap(), Reserve::Granted);
    assert_eq!(percent(), 90);
    set_limits(&s, "alpha", 100, 50);
    assert_eq!(percent(), 399);
    set_limits(&s, "alpha", 0, 0);
    assert_eq!(percent(), 100);
}

#[test]
fn reservations_reset_at_start_up() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 100, 10);
    assert_eq!(s.reserve_backup(T, 150, 5, NOW).unwrap(), Reserve::Granted);
    assert_eq!(s.reserve_backup(T, 100, 5, NOW).unwrap(), Reserve::Refused);
    s.release_backup(T, 1, 1, NOW).unwrap();
    assert_eq!(s.backup_usage(T, NOW).unwrap().reserved, u(149, 4));
    assert_eq!(s.reset_backup_reservations().unwrap(), 1);
    assert_eq!(s.reset_backup_reservations().unwrap(), 0);
    // Releasing more than is held stops at zero, never underflows.
    s.release_backup(T, 5, 5, NOW).unwrap();
    assert_eq!(s.backup_usage(T, NOW).unwrap().reserved, u(0, 0));
    assert_eq!(s.reserve_backup(T, 200, 20, NOW).unwrap(), Reserve::Granted);
}

#[test]
fn the_tail_never_runs_out_before_the_lock() {
    // Any upload time of a day, 00:00 and 23:59 included: still counted the second before
    // its lock ends, gone at most a day after.
    for offset in [0, 1, 3_600, DAY - 60, DAY - 1] {
        let (s, _d) = store();
        project(&s, "alpha", "t");
        let g = generation(&s, "alpha");
        let sent = (NOW / DAY - 10) * DAY + offset;
        let lock = sent + 30 * DAY;
        s.add_backup_tail("alpha", &g, &[entry("s1", 10, sent)], NOW)
            .unwrap();
        assert_eq!(
            s.backup_usage(T, lock - 1).unwrap().tail,
            u(10, 1),
            "{offset}"
        );
        assert_eq!(
            s.backup_usage(T, lock + DAY).unwrap().tail,
            u(0, 0),
            "{offset}"
        );
        // Its remembered file lives as long as its row: a replay before then is no-op.
        assert_eq!(s.prune_backup_ledger(lock - 1).unwrap(), (0, 0));
        assert_eq!(
            s.add_backup_tail("alpha", &g, &[entry("s1", 10, sent)], lock - 1)
                .unwrap(),
            Some(0)
        );
    }
}

#[test]
fn tail_rows_expire_on_the_day_boundary_after_the_lock() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let day_start = (NOW / DAY - 10) * DAY;
    let late = day_start + DAY - 60; // 23:59 UTC
    s.add_backup_tail(
        "alpha",
        &g,
        &[
            entry("midnight", 20, day_start),
            entry("late", 10, late),
            entry("future", 4, NOW + 99 * DAY),
        ],
        NOW,
    )
    .unwrap();
    // 00:00 exactly: its lock ends on a boundary, so the row ends with it.
    let midnight_lock = day_start + 30 * DAY;
    assert_eq!(s.backup_usage(T, midnight_lock - 1).unwrap().tail, u(34, 3));
    assert_eq!(s.backup_usage(T, midnight_lock).unwrap().tail, u(14, 2));
    // 23:59: counted past its own lock, to the next boundary, never before.
    let late_expiry = day_start + 31 * DAY;
    assert!(late_expiry >= late + 30 * DAY);
    assert_eq!(s.backup_usage(T, late + 30 * DAY).unwrap().tail, u(14, 2));
    assert_eq!(s.backup_usage(T, late_expiry).unwrap().tail, u(4, 1));
    // A future send time counts from now, not from the future.
    let now_expiry = (NOW / DAY + 31) * DAY;
    assert_eq!(s.backup_usage(T, now_expiry - 1).unwrap().tail, u(4, 1));
    assert_eq!(s.backup_usage(T, now_expiry).unwrap().tail, u(0, 0));
    // A version whose lock already ran out is never counted.
    assert_eq!(
        s.add_backup_tail("alpha", &g, &[entry("old", 1, NOW - 31 * DAY)], NOW)
            .unwrap(),
        Some(0)
    );

    assert_eq!(s.prune_backup_ledger(midnight_lock - 1).unwrap(), (0, 0));
    assert_eq!(s.prune_backup_ledger(midnight_lock).unwrap(), (1, 1));
    assert_eq!(s.prune_backup_ledger(late_expiry).unwrap(), (1, 1));
    assert_eq!(s.prune_backup_ledger(now_expiry).unwrap(), (1, 1));
    assert_eq!(s.prune_backup_ledger(now_expiry).unwrap(), (0, 0));
    // A replay after the sweep is skipped as expired, not charged again.
    assert_eq!(
        s.add_backup_tail("alpha", &g, &[entry("late", 10, late)], late_expiry)
            .unwrap(),
        Some(0)
    );
}

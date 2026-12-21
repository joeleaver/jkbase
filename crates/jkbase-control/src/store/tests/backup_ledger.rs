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

fn entry(segment: &str, bytes: u64, sent_unix: u64) -> TailEntry<'_> {
    TailEntry {
        segment_id: segment,
        bytes,
        sent_unix,
    }
}

fn u(bytes: u64, files: u64) -> Usage {
    Usage { bytes, files }
}

const T: LedgerOwner<'static> = LedgerOwner::Tenant("t");

#[test]
fn a_replayed_outbox_counts_each_segment_once() {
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
fn named_totals_follow_the_index_and_refuse_a_stale_generation() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    assert!(s.set_backup_named("alpha", &g, 100, 4).unwrap());
    assert!(s.set_backup_named("alpha", &g, 60, 3).unwrap());
    assert!(!s.set_backup_named("alpha", "stale", 1_000, 1).unwrap());
    assert!(!s.set_backup_named("nobody", &g, 1_000, 1).unwrap());
    assert_eq!(s.backup_usage(T, NOW).unwrap().named, u(60, 3));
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
    // The old incarnation's sender can't write onto the gone row.
    assert!(!s.set_backup_named("alpha", &g, 1, 1).unwrap());

    s.clear_project_tombstone("alpha").unwrap();
    quota_project(&s, "alpha", "t", 1_000, 100);
    let g2 = generation(&s, "alpha");
    let fresh = s.backup_usage(T, NOW).unwrap();
    assert_eq!(fresh.tail, u(350, 8), "the recreated project inherits it");
    assert_eq!(fresh.limit, u(2_000, 200));
    // The old generation's outbox stays refused; the new one's segment ids are its own.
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
    assert_eq!(s.backup_usage(T, NOW).unwrap().tail, u(399, 11));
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
    s.release_backup(T, 50, 1).unwrap();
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

#[test]
fn each_level_transition_fires_once() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 500, 1_000);
    let levels = |s: &Store| -> Vec<(LimitLevel, LimitLevel)> {
        s.drain_backup_notices(100)
            .unwrap()
            .into_iter()
            .map(|n| {
                assert_eq!(n.owner, BackupOwner::Tenant("t".into()));
                (n.from, n.to)
            })
            .collect()
    };
    assert_eq!(s.reserve_backup(T, 700, 1, NOW).unwrap(), Reserve::Granted);
    assert!(levels(&s).is_empty());
    assert_eq!(s.reserve_backup(T, 100, 1, NOW).unwrap(), Reserve::Granted);
    assert_eq!(s.reserve_backup(T, 10, 1, NOW).unwrap(), Reserve::Granted);
    assert_eq!(levels(&s), [(LimitLevel::Ok, LimitLevel::Warn)]);
    assert_eq!(s.reserve_backup(T, 200, 1, NOW).unwrap(), Reserve::Refused);
    assert_eq!(s.reserve_backup(T, 200, 1, NOW).unwrap(), Reserve::Refused);
    assert_eq!(levels(&s), [(LimitLevel::Warn, LimitLevel::Full)]);
    let state = s.backup_usage(T, NOW).unwrap().state;
    assert_eq!((state.level, state.since), (LimitLevel::Full, NOW));

    // Hovering just under a threshold doesn't flap back down.
    s.release_backup(T, 50, 0).unwrap(); // 760 of 1000
    assert_eq!(s.reserve_backup(T, 0, 0, NOW).unwrap(), Reserve::Granted);
    assert_eq!(levels(&s), [(LimitLevel::Full, LimitLevel::Warn)]);
    assert_eq!(s.reserve_backup(T, 0, 0, NOW).unwrap(), Reserve::Granted);
    assert!(levels(&s).is_empty(), "760 stays at 80%");
    // Down the other way, once.
    s.release_backup(T, 760, 3).unwrap();
    assert_eq!(s.reserve_backup(T, 1, 1, NOW).unwrap(), Reserve::Granted);
    assert_eq!(s.reserve_backup(T, 1, 1, NOW).unwrap(), Reserve::Granted);
    assert_eq!(levels(&s), [(LimitLevel::Warn, LimitLevel::Ok)]);
    // Straight from ok to full, and drained notices are gone.
    assert_eq!(s.reserve_backup(T, 999, 1, NOW).unwrap(), Reserve::Refused);
    let n = s.drain_backup_notices(100).unwrap();
    assert_eq!((n[0].from, n[0].to), (LimitLevel::Ok, LimitLevel::Full));
    assert_eq!((n[0].used, n[0].limit), (u(2, 2), u(1_000, 2_000)));
    assert!(s.drain_backup_notices(100).unwrap().is_empty());
}

#[test]
fn notices_drain_in_order_and_in_batches() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 50, 1_000);
    for _ in 0..3 {
        assert_eq!(s.reserve_backup(T, 200, 1, NOW).unwrap(), Reserve::Refused);
        s.reset_backup_reservations().unwrap();
        assert_eq!(s.reserve_backup(T, 0, 0, NOW).unwrap(), Reserve::Granted);
    }
    let first = s.drain_backup_notices(4).unwrap();
    assert_eq!(first.len(), 4);
    assert_eq!(first[0].to, LimitLevel::Full);
    assert_eq!(first[1].to, LimitLevel::Ok);
    assert_eq!(s.drain_backup_notices(4).unwrap().len(), 2);
}

#[test]
fn reservations_reset_at_start_up() {
    let (s, _d) = store();
    quota_project(&s, "alpha", "t", 100, 10);
    assert_eq!(s.reserve_backup(T, 150, 5, NOW).unwrap(), Reserve::Granted);
    assert_eq!(s.reserve_backup(T, 100, 5, NOW).unwrap(), Reserve::Refused);
    s.release_backup(T, 1, 1).unwrap();
    assert_eq!(s.backup_usage(T, NOW).unwrap().reserved, u(149, 4));
    assert_eq!(s.reset_backup_reservations().unwrap(), 1);
    assert_eq!(s.reset_backup_reservations().unwrap(), 0);
    // Releasing more than is held stops at zero, never underflows.
    s.release_backup(T, 5, 5).unwrap();
    assert_eq!(s.backup_usage(T, NOW).unwrap().reserved, u(0, 0));
    assert_eq!(s.reserve_backup(T, 200, 20, NOW).unwrap(), Reserve::Granted);
}

#[test]
fn the_tail_runs_out_thirty_days_after_the_upload_day() {
    let (s, _d) = store();
    project(&s, "alpha", "t");
    let g = generation(&s, "alpha");
    let sent = NOW - 10 * DAY;
    let expiry = (sent / DAY + 30) * DAY;
    s.add_backup_tail(
        "alpha",
        &g,
        &[entry("s1", 10, sent), entry("future", 4, NOW + 99 * DAY)],
        NOW,
    )
    .unwrap();
    assert_eq!(s.backup_usage(T, expiry - 1).unwrap().tail, u(14, 2));
    assert_eq!(s.backup_usage(T, expiry).unwrap().tail, u(4, 1));
    // A future send time counts from now, not from the future.
    let now_expiry = (NOW / DAY + 30) * DAY;
    assert_eq!(s.backup_usage(T, now_expiry - 1).unwrap().tail, u(4, 1));
    assert_eq!(s.backup_usage(T, now_expiry).unwrap().tail, u(0, 0));
    // A version whose lock already ran out is never counted.
    assert_eq!(
        s.add_backup_tail("alpha", &g, &[entry("old", 1, NOW - 31 * DAY)], NOW)
            .unwrap(),
        Some(0)
    );

    assert_eq!(s.prune_backup_ledger(expiry - 1).unwrap(), (0, 0));
    assert_eq!(s.prune_backup_ledger(expiry).unwrap(), (1, 1));
    assert_eq!(s.prune_backup_ledger(now_expiry).unwrap(), (1, 1));
    assert_eq!(s.prune_backup_ledger(now_expiry).unwrap(), (0, 0));
    // A replay after the sweep is skipped as expired, not charged again.
    assert_eq!(
        s.add_backup_tail("alpha", &g, &[entry("s1", 10, sent)], expiry)
            .unwrap(),
        Some(0)
    );
}

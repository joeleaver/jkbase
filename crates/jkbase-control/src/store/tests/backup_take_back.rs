use super::*;

const DAY: u64 = 86_400;
const NOW: u64 = 20_000 * DAY + 3_600;
const T: LedgerOwner<'static> = LedgerOwner::Tenant("t");

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

/// Project `id` of `tenant`, which may hold 1000 bytes and 10 files. Returns its generation.
fn registered(s: &Store, id: &str, tenant: &str) -> String {
    project(s, id, tenant);
    let quota = QuotaLimits {
        storage_bytes_max: 500,
        max_objects: 5,
        ..DEFAULT_QUOTA
    };
    s.set_quota(id, &quota).unwrap();
    s.project_generation(id).unwrap().unwrap()
}

fn add(s: &Store, g: &str, file_id: &str, bytes: u64, sent_unix: u64) -> Option<usize> {
    let entry = TailEntry {
        file_id,
        bytes,
        sent_unix,
    };
    s.add_backup_tail("alpha", g, &[entry], NOW).unwrap()
}

fn tail(s: &Store, owner: LedgerOwner<'_>, now: u64) -> (u64, u64) {
    let tail = s.backup_usage(owner, now).unwrap().tail;
    (tail.bytes, tail.files)
}

#[test]
fn a_file_taken_back_leaves_its_own_row_once() {
    let (s, _d) = store();
    let g = registered(&s, "alpha", "t");
    add(&s, &g, "a", 10, NOW);
    add(&s, &g, "b", 20, NOW);
    add(&s, &g, "old", 40, NOW - 3 * DAY);
    let take = |files: &[(&str, u64)], now| s.take_back_tail("alpha", &g, files, now).unwrap();
    assert_eq!(take(&[("a", 10), ("a", 10), ("never", 5)], NOW), Some(1));
    assert_eq!(tail(&s, T, NOW), (60, 2));
    assert_eq!(take(&[("a", 10)], NOW), Some(0), "once");
    assert_eq!(take(&[("old", 40)], NOW), Some(1));
    // Of the later day's row nothing went.
    assert_eq!(tail(&s, T, NOW + 29 * DAY), (20, 1));
    // More than its row holds was never what was counted.
    assert_eq!(take(&[("b", 21)], NOW), Some(0));
    assert_eq!(tail(&s, T, NOW), (20, 1));
    // One that ran out is the pruning's.
    assert_eq!(take(&[("b", 20)], NOW + 40 * DAY), Some(0));
    assert_eq!(take(&[("b", 20)], NOW), Some(1));
    assert_eq!(tail(&s, T, NOW), (0, 0));
    assert_eq!(s.prune_backup_ledger(NOW + 40 * DAY).unwrap(), (0, 0));

    assert_eq!(add(&s, &g, "a", 10, NOW), Some(1), "counted afresh");
    assert_eq!(tail(&s, T, NOW), (10, 1));
}

/// The transitions queued since, marked as told and taken.
fn notices(s: &Store) -> Vec<(LimitLevel, LimitLevel)> {
    let new = s.backup_alerts().unwrap();
    let (keys, went): (Vec<_>, Vec<_>) = new.into_iter().map(|(k, n)| (k, (n.from, n.to))).unzip();
    s.backup_alerted(&keys).unwrap();
    s.drain_backup_notices(9).unwrap();
    went
}

/// The owner's level and its notice go with it, not with the next send.
#[test]
fn the_level_follows_what_is_taken_back() {
    let (s, _d) = store();
    let g = registered(&s, "alpha", "t");
    add(&s, &g, "a", 990, NOW);
    assert_eq!(s.reserve_backup(T, 20, 1, NOW).unwrap(), Reserve::Refused);
    let level = || s.backup_usage(T, NOW).unwrap().state.level;
    assert_eq!(level(), LimitLevel::Warn);
    assert_eq!(notices(&s), [(LimitLevel::Ok, LimitLevel::Warn)]);
    s.take_back_tail("alpha", &g, &[("never", 1)], NOW).unwrap();
    assert_eq!(level(), LimitLevel::Warn);
    s.take_back_tail("alpha", &g, &[("a", 990)], NOW).unwrap();
    assert_eq!(level(), LimitLevel::Ok);
    assert_eq!(notices(&s), [(LimitLevel::Warn, LimitLevel::Ok)]);
}

#[test]
fn a_deleted_projects_files_leave_the_tail_they_are_in_or_none() {
    let (s, _d) = store();
    let g = registered(&s, "alpha", "t");
    add(&s, &g, "a", 10, NOW);
    add(&s, &g, "b", 20, NOW);
    s.tombstone_project("alpha").unwrap().unwrap();
    let take = |id, bytes| s.take_back_tail("alpha", &g, &[(id, bytes)], NOW).unwrap();
    assert_eq!(take("a", 10), Some(1));
    assert_eq!(tail(&s, T, NOW), (20, 1));

    s.clear_project_tombstone("alpha").unwrap();
    let g2 = registered(&s, "alpha", "u");
    add(&s, &g2, "c", 20, NOW);
    assert_eq!(take("b", 20), None);
    assert_eq!(tail(&s, T, NOW), (20, 1));
    assert_eq!(tail(&s, LedgerOwner::Tenant("u"), NOW), (20, 1));
}

use super::*;

const NOW: u64 = 1_700_000_000;
const DAY: u64 = 86_400;

fn del<'a>(
    owner: LedgerOwner<'a>,
    project: &'a str,
    seg: &'a str,
    bytes: u64,
    written: u64,
) -> EarlyDelete<'a> {
    EarlyDelete {
        owner,
        project_id: project,
        segment_id: seg,
        bytes,
        written_at: written,
    }
}

#[test]
fn early_deletes_count_until_day_30_and_only_once() {
    let (store, _p) = tmp_db();
    let t = LedgerOwner::Tenant("t");
    assert!(
        store
            .record_early_delete(&del(t, "a", "s1", 100, NOW - DAY), NOW)
            .unwrap()
    );
    // A replay of the same segment is a no-op.
    assert!(
        !store
            .record_early_delete(&del(t, "a", "s1", 100, NOW - DAY), NOW)
            .unwrap()
    );
    // Not early (written 30+ days ago), or empty: not counted.
    assert!(
        !store
            .record_early_delete(&del(t, "a", "s2", 50, NOW - 30 * DAY), NOW)
            .unwrap()
    );
    assert!(
        !store
            .record_early_delete(&del(t, "a", "s3", 0, NOW), NOW)
            .unwrap()
    );
    // Another project of the same tenant counts toward the tenant.
    assert!(
        store
            .record_early_delete(&del(t, "b", "s4", 7, NOW), NOW)
            .unwrap()
    );
    assert_eq!(store.tenant_early_delete_bytes(t, NOW).unwrap(), 107);
    assert_eq!(
        store
            .tenant_early_delete_bytes(LedgerOwner::Tenant("u"), NOW)
            .unwrap(),
        0
    );
    // Written NOW - 1 day: counts until NOW + 29 days, then stops.
    assert_eq!(
        store
            .tenant_early_delete_bytes(t, NOW + 29 * DAY - 1)
            .unwrap(),
        107
    );
    assert_eq!(
        store.tenant_early_delete_bytes(t, NOW + 29 * DAY).unwrap(),
        7
    );
    assert_eq!(
        store.tenant_early_delete_bytes(t, NOW + 30 * DAY).unwrap(),
        0
    );
    // A future write time is taken as now.
    assert!(
        store
            .record_early_delete(&del(t, "a", "s5", 1, NOW + 99 * DAY), NOW)
            .unwrap()
    );
    assert_eq!(
        store
            .tenant_early_delete_bytes(t, NOW + 30 * DAY - 1)
            .unwrap(),
        8
    );
}

#[test]
fn ledger_outlives_the_project_and_tenantless_projects_are_their_own_owner() {
    let (store, _p) = tmp_db();
    project(&store, "a", "t");
    let t = LedgerOwner::of(Some("t"), "a");
    store
        .record_early_delete(&del(t, "a", "s1", 100, NOW), NOW)
        .unwrap();
    assert!(store.delete_project("a").unwrap());
    assert_eq!(
        store.tenant_early_delete_bytes(t, NOW).unwrap(),
        100,
        "survives the project"
    );

    // A tenantless project charges itself; a tenant later on the same slug neither inherits that
    // tail nor sheds its own into it.
    let p = LedgerOwner::of(None, "legacy");
    assert_eq!(p, LedgerOwner::Project("legacy"));
    store
        .record_early_delete(&del(p, "legacy", "s2", 9, NOW), NOW)
        .unwrap();
    assert_eq!(store.tenant_early_delete_bytes(p, NOW).unwrap(), 9);
    assert_eq!(
        store
            .tenant_early_delete_bytes(LedgerOwner::Tenant("legacy"), NOW)
            .unwrap(),
        0
    );
    // Segment ids are remembered per project.
    assert!(
        store
            .record_early_delete(&del(LedgerOwner::Tenant("u"), "x", "s1", 1, NOW), NOW)
            .unwrap()
    );
}

#[test]
fn rows_merge_per_write_day_and_a_batch_is_one_commit() {
    let (store, _p) = tmp_db();
    let t = LedgerOwner::Tenant("t");
    let day_start = (NOW / DAY) * DAY;
    let segs: Vec<String> = (0..50).map(|i| format!("seg{i}")).collect();
    let batch: Vec<EarlyDelete> = segs
        .iter()
        .enumerate()
        .map(|(i, s)| del(t, "a", s, 10, day_start + i as u64))
        .collect();
    assert_eq!(
        store.record_early_deletes(&batch, day_start + DAY).unwrap(),
        50
    );
    assert_eq!(
        store.record_early_deletes(&batch, day_start + DAY).unwrap(),
        0,
        "replay"
    );
    // Fifty objects written on one day: still one row, expiring 30 days after the latest write.
    let total = |at| store.tenant_early_delete_bytes(t, at).unwrap();
    assert_eq!(total(day_start + 49 + 30 * DAY - 1), 500);
    assert_eq!(total(day_start + 49 + 30 * DAY), 0);
    // A bad id refuses the whole batch.
    let bad = [del(t, "a", "ok", 1, NOW), del(t, "a", "bad\0id", 1, NOW)];
    assert!(store.record_early_deletes(&bad, NOW).is_err());
    assert!(
        store
            .record_early_delete(&del(t, "a", "ok", 1, NOW), NOW)
            .unwrap(),
        "nothing written"
    );
}

/// Every counted segment is remembered, however many one row merges: the sweep replays all
/// remote garbage every pass, so one forgotten would be charged again each time.
#[test]
fn replays_count_nothing_at_any_count() {
    let (store, _p) = tmp_db();
    let t = LedgerOwner::Tenant("t");
    let n = 10_001u64;
    let segs: Vec<String> = (0..n).map(|i| format!("s{i}")).collect();
    let batch: Vec<EarlyDelete> = segs.iter().map(|s| del(t, "a", s, 1, NOW)).collect();
    assert_eq!(store.record_early_deletes(&batch, NOW).unwrap() as u64, n);
    for _ in 0..2 {
        assert_eq!(store.record_early_deletes(&batch, NOW).unwrap(), 0);
    }
    assert_eq!(store.tenant_early_delete_bytes(t, NOW).unwrap(), n);
}

/// A segment is charged once whoever a later pass takes for its owner.
#[test]
fn a_segment_is_charged_to_one_owner_only() {
    let (store, _p) = tmp_db();
    let t = LedgerOwner::Tenant("t");
    let p = LedgerOwner::Project("a");
    assert!(
        store
            .record_early_delete(&del(t, "a", "s1", 5, NOW), NOW)
            .unwrap()
    );
    assert!(
        !store
            .record_early_delete(&del(p, "a", "s1", 5, NOW), NOW)
            .unwrap()
    );
    assert_eq!(store.tenant_early_delete_bytes(p, NOW).unwrap(), 0);
    assert_eq!(store.tenant_early_delete_bytes(t, NOW).unwrap(), 5);
}

#[test]
fn month_display_and_pruning() {
    let (store, _p) = tmp_db();
    let t = LedgerOwner::Tenant("t");
    let month = month_start_epoch(NOW);
    // Written before the month began, expiring 10 days into it.
    let old_write = month - 20 * DAY;
    store
        .record_early_delete(&del(t, "a", "old", 5, old_write), month)
        .unwrap();
    store
        .record_early_delete(&del(t, "a", "new", 7, NOW), NOW)
        .unwrap();
    store
        .record_early_delete(&del(t, "b", "other", 100, NOW), NOW)
        .unwrap();
    // Counted at some point this month: both of a's rows, not b's.
    assert_eq!(
        store.project_early_delete_bytes_month(t, "a", NOW).unwrap(),
        12
    );
    // Pruning this month: the old row's remembered id is past its expiry and goes, but the row
    // itself counted this month and stays for the display.
    assert_eq!(store.prune_slow_ledger(NOW).unwrap(), (0, 1));
    assert_eq!(
        store.project_early_delete_bytes_month(t, "a", NOW).unwrap(),
        12
    );
    // Next month: the old row ran out before it began and goes.
    let next = month_start_epoch(NOW + 40 * DAY);
    assert_eq!(store.prune_slow_ledger(next).unwrap(), (1, 0));
    assert_eq!(
        store
            .project_early_delete_bytes_month(t, "a", next)
            .unwrap(),
        7
    );
}

#[test]
fn tenant_slow_total_adds_live_bytes_of_its_projects_and_the_tail() {
    let (store, _p) = tmp_db();
    project(&store, "a", "t");
    project(&store, "b", "t");
    project(&store, "c", "u");
    let t = LedgerOwner::Tenant("t");
    store
        .record_early_delete(&del(t, "gone", "s", 1000, NOW), NOW)
        .unwrap();
    let live = |p: &str| -> Result<u64> {
        Ok(match p {
            "a" => 10,
            "b" => 20,
            "c" => 1 << 40,
            _ => unreachable!("only the tenant's projects are asked"),
        })
    };
    let mut asked = Vec::new();
    let total = store
        .tenant_slow_bytes_in_force(t, NOW, |p| {
            asked.push(p.to_string());
            live(p)
        })
        .unwrap();
    assert_eq!(total, 1030);
    asked.sort();
    assert_eq!(asked, vec!["a", "b"]);
    // A failing per-project figure fails the total (never undercounts).
    assert!(
        store
            .tenant_slow_bytes_in_force(t, NOW, |_| anyhow::bail!("engine down"))
            .is_err()
    );
}

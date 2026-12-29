use super::*;

/// A month ends at the first second of the next, whatever its length and the year's.
#[test]
fn a_month_ends_where_the_next_begins() {
    let at = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp() as u64;
    for (start, next, days) in [
        ("2027-02-01T00:00:00Z", "2027-03-01T00:00:00Z", 28),
        ("2028-02-01T00:00:00Z", "2028-03-01T00:00:00Z", 29),
        ("2026-04-01T00:00:00Z", "2026-05-01T00:00:00Z", 30),
        ("2026-12-01T00:00:00Z", "2027-01-01T00:00:00Z", 31),
    ] {
        let (start, next) = (at(start), at(next));
        assert_eq!(next - start, days * 86_400);
        for now in [start, start + 86_400, next - 1] {
            assert_eq!(month_bounds(now), (start, next));
        }
        assert_eq!(month_bounds(next).0, next);
    }
}

#[test]
fn build_usage_accumulates_and_sums_month_to_date() {
    let (store, _p) = tmp_db();
    let month_start = month_start_epoch(1_700_000_000);
    let h0 = month_start; // first hour of the month
    let h1 = month_start + 3600;
    // Two builds in different hours of the same month.
    store.add_build_usage("p", h0, 30).unwrap();
    store.add_build_usage("p", h0, 12).unwrap(); // same hour accumulates
    store.add_build_usage("p", h1, 8).unwrap();
    // A different project must not leak in.
    store.add_build_usage("other", h0, 999).unwrap();

    let mtd = store.sum_month_to_date("p", month_start).unwrap();
    assert_eq!(mtd.build_seconds, 50);
    // build_seconds is independent of runtime CPU jiffies.
    assert_eq!(mtd.cpu_jiffies, 0);

    // A build before the month boundary is excluded.
    store.add_build_usage("p", month_start - 3600, 100).unwrap();
    assert_eq!(
        store
            .sum_month_to_date("p", month_start)
            .unwrap()
            .build_seconds,
        50
    );
}

/// A tick's samples are one commit: a row whose bucket can't be read is named and left as it is, and
/// the others are billed all the same.
#[test]
fn an_unreadable_bucket_costs_no_other_row_its_usage() {
    let (store, _p) = tmp_db();
    let key = Store::usage_key("bad", 0);
    let txn = store.db.begin_write().unwrap();
    txn.open_table(USAGE).unwrap().insert(key.as_str(), b"{".as_slice()).unwrap();
    txn.commit().unwrap();
    let tick = ["a", "bad", "b"].map(|row| UsageSample {
        row: row.into(),
        rx_bytes: 7,
        ..Default::default()
    });
    for _ in 0..2 {
        let unreadable = store.add_usage_samples(0, 60, &tick).unwrap();
        assert_eq!(unreadable.iter().map(|(row, _)| row.as_str()).collect::<Vec<_>>(), ["bad"]);
    }
    for row in ["a", "b"] {
        assert_eq!(store.sum_month_to_date(row, 0).unwrap().rx_bytes, 14);
    }
}

#[test]
fn usage_accumulates_and_sums_month_to_date() {
    let (store, path) = tmp_db();
    let h0: u64 = 1_700_000_000 / 3600 * 3600; // some hour
    let h1 = h0 + 3600;
    // two samples in h0, one in h1
    store.add_usage("a", h0, 10, 100, 200, 1000, 60).unwrap();
    store.add_usage("a", h0, 5, 50, 60, 1000, 60).unwrap();
    store.add_usage("a", h1, 7, 70, 80, 2000, 60).unwrap();
    store.add_usage("b", h0, 99, 9, 9, 9, 60).unwrap();

    let buckets = store.list_usage_for_project("a", 0, u64::MAX).unwrap();
    assert_eq!(buckets.len(), 2, "two hour buckets for a");
    assert_eq!(buckets[0].cpu_jiffies, 15, "h0 accumulated 10+5");
    assert_eq!(buckets[0].sample_count, 2);
    assert_eq!(buckets[0].storage_bytes_last, 1000);

    // month-to-date from h0 sums both hours; storage = latest gauge (h1)
    let mtd = store.sum_month_to_date("a", h0).unwrap();
    assert_eq!(mtd.cpu_jiffies, 22);
    assert_eq!(mtd.rx_bytes, 220);
    assert_eq!(mtd.tx_bytes, 340);
    assert_eq!(mtd.storage_bytes, 2000, "latest gauge, not summed");

    // window starting after h0 excludes it
    let mtd_h1 = store.sum_month_to_date("a", h1).unwrap();
    assert_eq!(mtd_h1.cpu_jiffies, 7);

    // prune older than h1 drops h0 only (for all projects)
    let pruned = store.prune_usage(h1).unwrap();
    assert_eq!(pruned, 2, "a@h0 and b@h0");
    assert_eq!(
        store
            .list_usage_for_project("a", 0, u64::MAX)
            .unwrap()
            .len(),
        1
    );

    // purge drops the rest for a, leaves nothing
    store.purge_usage("a").unwrap();
    assert!(
        store
            .list_usage_for_project("a", 0, u64::MAX)
            .unwrap()
            .is_empty()
    );

    let _ = std::fs::remove_file(&path);
}

/// A project's month is the sum over its VMs' rows, but for storage (the app row has every disk);
/// a project whose id begins or ends like one of the rows isn't in it.
#[test]
fn a_projects_month_adds_up_its_vms() {
    let (store, _p) = tmp_db();
    let h0 = month_start_epoch(1_700_000_000);
    for (row, n) in [("p", 1), ("p.db", 2), ("p-db", 100), ("p2", 100), ("o", 100), ("q.db", 100)] {
        let row = row.to_string();
        let (rx_bytes, tx_bytes, storage_bytes) = (10 * n, 100 * n, 1000 * n);
        let s = UsageSample { row, cpu_jiffies: n, rx_bytes, tx_bytes, storage_bytes, warm_seconds: n };
        store.add_usage_samples(h0, 60, &[s]).unwrap();
    }
    let mtd = store.project_month_to_date("p", h0).unwrap();
    assert_eq!((mtd.cpu_jiffies, mtd.rx_bytes, mtd.tx_bytes, mtd.warm_seconds), (3, 30, 300, 3));
    assert_eq!(mtd.bandwidth_bytes(), 330);
    assert_eq!(mtd.storage_bytes, 1000);
    assert_eq!(store.sum_month_to_date("p", h0).unwrap().rx_bytes, 10, "one row");
}

#[test]
fn mail_bytes_count_against_the_bandwidth_cap() {
    let mtd = MonthToDate {
        rx_bytes: 10,
        tx_bytes: 20,
        mail_bytes: 5,
        mail_sent: 99,
        ..Default::default()
    };
    assert_eq!(mtd.bandwidth_bytes(), 35, "messages sent are not bytes");
    let huge = MonthToDate {
        rx_bytes: u64::MAX,
        mail_bytes: 1,
        ..Default::default()
    };
    assert_eq!(huge.bandwidth_bytes(), u64::MAX);
}

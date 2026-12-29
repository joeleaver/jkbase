use super::*;

/// 2027-01-15.
const NOW: u64 = 1_800_000_000;

fn cap(store: &Store, bytes: u64) {
    let limits = QuotaLimits {
        bandwidth_bytes_per_month: bytes,
        ..DEFAULT_QUOTA
    };
    store.set_quota("p", &limits).unwrap();
}

/// A project that moved 100 bytes in [`NOW`]'s month, under a cap of 99.
fn over() -> Store {
    let (store, _p) = tmp_db();
    let hour = NOW / 3600 * 3600;
    store.add_usage("p", hour, 0, 60, 40, 0, 60).unwrap();
    cap(&store, 99);
    store
}

#[test]
fn a_block_says_when_it_ends_and_ends_then() {
    let store = over();
    assert_eq!(store.bandwidth_block("p", NOW).unwrap(), None);
    assert!(store.update_bandwidth_block("p", NOW).unwrap());
    let told = "this project is over its monthly bandwidth limit, so it can't be deployed or \
                started until 1 February 2027, 00:00 UTC, or until its limit is raised";
    let february = next_month_start_epoch(NOW);
    for now in [NOW, february - 1] {
        assert_eq!(
            store.bandwidth_block("p", now).unwrap().as_deref(),
            Some(told)
        );
    }
    // Before any tick has cleared it.
    assert_eq!(store.bandwidth_block("p", february).unwrap(), None);
    assert!(
        store
            .get_quota_status("p")
            .unwrap()
            .unwrap()
            .bandwidth_blocked
    );
    assert_eq!(store.bandwidth_block("other", NOW).unwrap(), None);
}

#[test]
fn the_next_month_starts_on_its_first() {
    // 2026-12-01, 2026-12-31 23:59:59 -> 2027-01-01; 2028-02-29 -> 2028-03-01.
    for (now, next) in [
        (1_796_083_200, 1_798_761_600),
        (1_798_761_599, 1_798_761_600),
        (1_835_395_200, 1_835_481_600),
    ] {
        assert_eq!(next_month_start_epoch(now), next, "{now}");
    }
}

/// A tick that summed the usage before the raise writes after it.
#[test]
fn a_late_tick_goes_by_the_raised_cap() {
    let store = over();
    assert!(store.update_bandwidth_block("p", NOW).unwrap());
    cap(&store, 100);
    assert!(!store.update_bandwidth_block("p", NOW).unwrap());
    assert!(!store.settle_bandwidth_block("p", 100, NOW).unwrap());
    assert_eq!(store.bandwidth_block("p", NOW).unwrap(), None);
}

/// Every tick settles every project: one that changes nothing leaves the row alone.
#[test]
fn a_block_is_written_once_a_month() {
    let store = over();
    let row = || {
        let status = store.get_quota_status("p").unwrap();
        status.map(|s| (s.bandwidth_blocked, s.blocked_at))
    };
    assert!(!store.settle_bandwidth_block("p", 99, NOW).unwrap());
    assert_eq!(row(), None);
    assert!(store.settle_bandwidth_block("p", 100, NOW).unwrap());
    assert!(store.settle_bandwidth_block("p", 100, NOW + 60).unwrap());
    assert_eq!(row(), Some((true, NOW)));
    // Over in the new month too: blocked anew, as that month's.
    let next = next_month_start_epoch(NOW);
    assert!(store.settle_bandwidth_block("p", 100, next).unwrap());
    assert_eq!(row(), Some((true, next)));
    assert!(store.bandwidth_block("p", next).unwrap().is_some());
}

#[test]
fn an_unreadable_block_is_an_error() {
    let store = over();
    let txn = store.db.begin_write().unwrap();
    txn.open_table(QUOTA_STATUS)
        .unwrap()
        .insert("p", b"{".as_slice())
        .unwrap();
    txn.commit().unwrap();
    assert!(store.bandwidth_block("p", NOW).is_err());
    assert!(store.update_bandwidth_block("p", NOW).is_err());
}

/// Bytes sent from the `storage.` host, however many, are on record and block nobody.
#[test]
fn storage_downloads_block_nobody() {
    let (store, _p) = tmp_db();
    cap(&store, 99);
    let hour = NOW / 3600 * 3600;
    // A bucket from before there was such a figure.
    let old = r#"{"project_id":"p","hour_epoch":HOUR,"cpu_jiffies":0,"rx_bytes":60,"tx_bytes":39,
        "storage_byte_seconds":0,"storage_bytes_last":0,"sample_count":1}"#
        .replace("HOUR", &hour.to_string());
    let txn = store.db.begin_write().unwrap();
    txn.open_table(USAGE)
        .unwrap()
        .insert(Store::usage_key("p", hour).as_str(), old.as_bytes())
        .unwrap();
    txn.commit().unwrap();
    let sent = UsageSample {
        row: "p".into(),
        storage_download_bytes: 1 << 50,
        ..Default::default()
    };
    assert!(!sent.is_zero());
    store.add_sample(&sent, hour, 60);
    let month = store
        .project_month_to_date("p", month_start_epoch(NOW))
        .unwrap();
    assert_eq!(month.storage_download_bytes, 1 << 50);
    assert_eq!(month.bandwidth_bytes(), 99);
    assert!(!store.update_bandwidth_block("p", NOW).unwrap());
    assert_eq!(store.bandwidth_block("p", NOW).unwrap(), None);
}

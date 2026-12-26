//! What disk backups are billed on ([`Store::disk_billed`]). Days are counted from the epoch.

use super::disk_backup::{begin, copy, row, set, store};
use super::*;
use jkbase_backup::ItemId;
use test_support::{edit_backup_copy, edit_backup_item};

const DAY: u64 = 86_400;

struct Disk {
    s: Store,
    _dir: tempfile::TempDir,
}

/// `(bytes, from, until)`, the times in hours.
type Span = (u64, u64, u64);

impl Disk {
    fn new() -> Self {
        let (s, _dir) = store();
        project(&s, "alpha", "t");
        Self { s, _dir }
    }

    /// On at hour `on`, off at hour `off`, with a copy of `bytes` sent at each hour of `copies`,
    /// called `{bytes}@{hour}`.
    fn item(&self, on: u64, off: Option<u64>, copies: &[(u64, u64)]) -> ItemId {
        set(&self.s, "alpha", true);
        let item = begin(&self.s, "alpha").unwrap();
        for (bytes, sent) in copies {
            let name = format!("{bytes}@{sent}");
            copy(&self.s, &item, &name, *bytes).unwrap();
            edit_backup_copy(&self.s, &item, &name, |c| c.sent_unix = sent * 3600);
        }
        if off.is_some() {
            set(&self.s, "alpha", false);
        }
        edit_backup_item(&self.s, &item, |i| {
            i.created_unix = on * 3600;
            i.retired_unix = off.map(|h| h * 3600);
        });
        item
    }

    fn billed(&self, now: u64) -> Vec<Span> {
        let p = row(&self.s, "alpha");
        let spans = self.s.disk_billed(&p, now * 3600).unwrap();
        let hours = |t: u64| {
            assert_eq!(t % 3600, 0);
            t / 3600
        };
        let v = spans.iter();
        v.map(|s| (s.bytes, hours(s.from), hours(s.until)))
            .collect()
    }
}

/// Each copy's figure holds until the next, the last until it is turned off or now; one without a
/// figure changes nothing. On again adds, never twice for the same time.
#[test]
fn from_each_copy_to_the_next_and_not_once_off() {
    let d = Disk::new();
    d.item(90, Some(130), &[(10, 100), (20, 120)]);
    let b = d.item(140, None, &[(5, 150), (6, 170), (7, 190)]);
    let want = [(10, 100, 120), (20, 120, 130), (5, 150, 170)];
    assert_eq!(d.billed(180), [&want[..], &[(6, 170, 180)]].concat());
    let first = [want[0], want[1], (5, 150, 160)];
    assert_eq!(d.billed(160), first, "nothing still to come");
    assert_eq!(d.billed(150), want[..2], "nothing before the first copy");
    edit_backup_copy(&d.s, &b, "6@170", |c| c.billed_bytes = None);
    let want = [(10, 100, 120), (20, 120, 130), (5, 150, 180)];
    assert_eq!(d.billed(180), want);
}

/// Nights without a copy aren't billed, whatever stopped them.
#[test]
fn a_copy_is_billed_for_two_days_at_most() {
    let d = Disk::new();
    let a = d.item(90, None, &[(10, 100), (20, 124), (30, 400)]);
    let want = [(10, 100, 124), (20, 124, 172), (30, 400, 448)];
    assert_eq!(d.billed(1_000), want);
    // The limit is the copy's own that has a figure.
    edit_backup_copy(&d.s, &a, "20@124", |c| c.billed_bytes = None);
    assert_eq!(d.billed(1_000), [(10, 100, 148), (30, 400, 448)]);
}

/// The clock was 20 days ahead at the turn-off: nothing after the last copy is billed, neither while
/// that time is to come nor once it has passed.
#[test]
fn a_turn_off_dated_ahead_bills_nothing_after_it() {
    let d = Disk::new();
    d.item(90, Some(124 + 480), &[(10, 100), (20, 120)]);
    for now in [130, 200, 603, 605, 2_000] {
        assert_eq!(d.billed(now), [(10, 100, 120)], "at {now}");
    }
    d.item(126, None, &[(5, 144)]);
    assert_eq!(d.billed(160), [(10, 100, 120), (5, 144, 160)]);

    // Ahead by a day only: told while that is to come, and by the next turn-on.
    let d = Disk::new();
    d.item(90, Some(148), &[(10, 100), (20, 120)]);
    assert_eq!(d.billed(130), [(10, 100, 120)]);
    d.item(126, None, &[]);
    assert_eq!(d.billed(160), [(10, 100, 120), (20, 120, 126)]);
}

/// Copies dated before the turn-on, by a clock that was behind, are billed only from it.
#[test]
fn nothing_before_it_was_turned_on() {
    let d = Disk::new();
    d.item(100, None, &[(10, 20), (20, 90), (30, 110)]);
    assert_eq!(d.billed(120), [(20, 100, 110), (30, 110, 120)]);
}

/// One item is on at a time, so where their times overlap the clock was wrong, and one ends where
/// the next begins.
#[test]
fn never_twice_for_the_same_time() {
    let d = Disk::new();
    d.item(90, Some(160), &[(10, 100), (11, 140)]);
    d.item(130, Some(170), &[(20, 135), (21, 150)]);
    d.item(155, None, &[(30, 156)]);
    let want = [
        (10, 100, 130),
        (20, 135, 150),
        (21, 150, 155),
        (30, 156, 190),
    ];
    assert_eq!(d.billed(190), want);
}

/// An earlier item dated later than the one that is on doesn't end that one, nor does one whose
/// times say nothing.
#[test]
fn a_wrong_time_of_an_earlier_one_does_not_stop_the_billing() {
    let d = Disk::new();
    d.item(180, Some(185), &[(10, 182)]);
    d.item(60, Some(90), &[(5, 65)]);
    d.item(80, Some(70), &[(20, 81)]);
    d.item(100, None, &[(30, 110), (31, 170), (32, 200)]);
    let want = [(5, 65, 90), (30, 110, 158), (31, 170, 200), (32, 200, 220)];
    assert_eq!(d.billed(220), want);
}

/// A copy found bad, or lost, isn't billed, nor the one before it for its night; good or there
/// again, it is.
#[test]
fn a_copy_found_bad_or_lost_is_not_billed() {
    let d = Disk::new();
    let a = d.item(90, None, &[(10, 100), (20, 124), (30, 148)]);
    let edit = |f: &dyn Fn(&mut BackupCopy)| edit_backup_copy(&d.s, &a, "20@124", f);
    let all = [(10, 100, 124), (20, 124, 148), (30, 148, 160)];
    let verdict = |good| CopyVerdict {
        good,
        checked_unix: 130 * 3600,
    };
    let absent = |why, since_unix| CopyAbsent {
        why,
        since_unix,
        said_unix: since_unix,
    };
    edit(&|c| c.verdict = Some(verdict(false)));
    assert_eq!(d.billed(160), [all[0], all[2]]);
    edit(&|c| c.billed_bytes = None);
    assert_eq!(d.billed(160), [all[0], all[2]], "nor by the one before");
    edit(&|c| c.billed_bytes = Some(20));
    edit(&|c| c.verdict = Some(verdict(true)));
    assert_eq!(d.billed(160), all);
    for why in [Absence::FileMissing, Absence::Gone, Absence::MayBeGone] {
        edit(&|c| c.absent = Some(absent(why, 130 * 3600)));
        assert_eq!(d.billed(160), [all[0], all[2]], "{why:?}");
        edit(&|c| c.absent = None);
        assert_eq!(d.billed(160), all);
    }
    // Deleted when its lock had run out, as every copy is: it was there while it was billed.
    edit(&|c| c.absent = Some(absent(Absence::Gone, 124 * 3600 + 30 * DAY)));
    assert_eq!(d.billed(160), all);
}

/// Each item is billed at the price its owner agreed to; the first there was if it doesn't say.
#[test]
fn at_the_price_agreed_to() {
    let d = Disk::new();
    let a = d.item(90, Some(110), &[(10, 100)]);
    d.item(120, None, &[(20, 130)]);
    let prices = |now: u64| -> Vec<u64> {
        let spans = d.s.disk_billed(&row(&d.s, "alpha"), now * 3600).unwrap();
        spans.iter().map(|s| s.micro_usd_per_gb_month).collect()
    };
    for (kept, want) in [(Some(7), 7), (None, 300_000)] {
        edit_backup_item(&d.s, &a, |i| i.agreed_micro_usd_per_gb_month = kept);
        assert_eq!(prices(140), [want, 300_000]);
    }
}

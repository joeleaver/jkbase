use super::*;
use jkbase_backup::ItemId;

const NOW: u64 = 20_000 * DAY;

fn baseline(items: &[Subject], main: u64, parts: std::ops::Range<u8>, size: u64) -> Baseline {
    Baseline {
        parts: parts.map(|p| ([p; 16], size)).collect(),
        mains: items.iter().map(|s| (*s, main)).collect(),
    }
}

fn subjects(n: usize) -> Vec<Subject> {
    (0..n).map(|_| Subject::Item(ItemId::random())).collect()
}

fn mailed(was: &Baseline, is: &Baseline, days: &[u64]) -> Option<Email> {
    let mut g = Growth {
        days: days.iter().copied().collect(),
        counted: None,
    };
    count(Some(was), is, &mut g, &HashMap::new(), NOW).unwrap()
}

#[test]
fn over_a_tenth_of_the_items_or_bytes_is_mailed() {
    let all = subjects(20);
    let was = baseline(&all, 0, 0..100, 10);
    // Exactly a tenth is not over it.
    assert!(mailed(&was, &baseline(&all[2..], 0, 0..100, 10), &[]).is_none());
    let e = mailed(&was, &baseline(&all[3..], 0, 0..100, 10), &[]).unwrap();
    assert!(e.body.contains("3 of 20 items") && e.body.contains("10% of the items"));
    assert!(mailed(&was, &baseline(&all, 0, 10..100, 10), &[]).is_none());
    let e = mailed(&was, &baseline(&all, 0, 11..100, 10), &[]).unwrap();
    assert!(e.body.contains("10% of the bytes"));
}

#[test]
fn over_twice_the_usual_growth_is_mailed_once_there_is_a_usual() {
    let all = subjects(1);
    let was = baseline(&all, 0, 0..200, 100);
    let is = baseline(&all, 0, 9..200, 100);
    assert!(mailed(&was, &is, &[300; 6]).is_none(), "too little history");
    assert!(mailed(&was, &is, &[300; 7]).is_some());
    assert!(mailed(&was, &is, &[450; 7]).is_none());
    // A week without growth doesn't make every deletion a large one: 1% counts as usual.
    assert!(mailed(&was, &baseline(&all, 0, 4..200, 100), &[0; 7]).is_none());
    assert!(mailed(&was, &baseline(&all, 0, 5..200, 100), &[0; 7]).is_some());
}

/// A new index or tar every night replaces the last: no deletion, unless it shrinks.
#[test]
fn a_replaced_main_file_counts_by_its_shrinking() {
    let all = subjects(1);
    let was = baseline(&all, 1000, 0..0, 0);
    assert!(mailed(&was, &baseline(&all, 1100, 0..0, 0), &[]).is_none());
    assert!(mailed(&was, &baseline(&all, 900, 0..0, 0), &[]).is_none());
    assert!(mailed(&was, &baseline(&all, 899, 0..0, 0), &[]).is_some());
}

#[test]
fn a_day_is_counted_once_and_a_month_remembered() {
    let all = subjects(1);
    let mut g = Growth::default();
    let mut was: Option<Baseline> = None;
    for day in 0..40u64 {
        let is = baseline(&all, 100 * (day + 1), 0..0, 0);
        let now = NOW + day * DAY;
        let none = HashMap::new();
        let mut at = |t| count(was.as_ref(), &is, &mut g, &none, t);
        assert!(matches!(at(now), Some(None)));
        assert_eq!(at(now + 60), None);
        was = Some(is);
    }
    assert_eq!(g.days, [100; 30]);
    // A clock gone back counts nothing either.
    let (is, none) = (Baseline::default(), HashMap::new());
    assert_eq!(count(was.as_ref(), &is, &mut g, &none, NOW), None);
}

/// The email fits the report's limits with any number of items, and gives a date to act by.
#[test]
fn the_email_is_short_and_dated() {
    let all = subjects(5000);
    let was = baseline(&all, 1 << 40, 0..0, 0);
    let e = mailed(&was, &Baseline::default(), &[]).unwrap();
    assert!(e.subject.len() + e.body.len() < 4096);
    assert!(e.body.contains("and 4980 more"));
    assert_eq!(date(NOW / DAY), (2024, 10, 4));
    assert!(e.body.contains("before 2024-11-02"));
    assert_eq!(date(19_782), (2024, 2, 29));
    assert_eq!(date(0), (1970, 1, 1));
}

/// Thousands of made-up items retired together with a real one don't hide it.
#[test]
fn the_items_known_longest_are_named_first() {
    let all = subjects(5000);
    let was = baseline(&all, 1, 0..0, 0);
    let real = *all.iter().max().unwrap();
    let mut since: HashMap<_, _> = all.iter().map(|s| (*s, 9)).collect();
    since.insert(real, 3);
    let mut g = Growth::default();
    let e = count(Some(&was), &Baseline::default(), &mut g, &since, NOW);
    let (Subject::Item(id), Some(Some(e))) = (real, e) else {
        panic!()
    };
    assert!(e.body.contains(&id.to_hex()));
}

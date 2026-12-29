//! That a report fits, at the real limit, with more in the buckets than it can name.

use super::*;
use crate::checker::CopyKind;
use crate::notes::Checked;
use crate::view::{CopyView, DAY, FileVersion, Listed, Lock, Marker};
use jkbase_backup::report::Subject;
use jkbase_backup::{ItemId, ItemKind};

const NOW: u64 = 20_000 * DAY;

fn listed(version: &str, days: u64) -> Listed {
    Listed {
        version: version.into(),
        uploaded: NOW - days * DAY,
        size: 1,
        lock: Lock {
            until: NOW - 1,
            compliance: true,
        },
    }
}

fn copy(n: usize, days: u64, item: ItemId) -> CopyView {
    // The longest names there can be.
    let name = CopyName {
        record: format!("r/{n:0>198}"),
        version_id: "v".repeat(1024),
    };
    CopyView {
        side: Side::Nightly,
        at: listed(&name.version_id, days),
        name,
        subject: Subject::Item(item),
        kind: CopyKind::Item(ItemKind::Files),
        owner: None,
        misplaced: false,
        main: None,
        files: vec![],
        lists: vec![],
        missing: 0,
        late: false,
        discarded: false,
        uncheckable: false,
        gone: false,
    }
}

fn file(side: Side, days: u64) -> FileVersion {
    FileVersion {
        side,
        id: ObjectId::random(),
        at: listed("v", days),
        gone: false,
    }
}

/// Counts what is written to it.
struct Count(usize);

impl std::io::Write for Count {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0 += b.len();
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Everything a hostile server could fill a report with, all at once, and each part full.
#[tokio::test]
async fn a_report_fits_whatever_the_buckets_hold() {
    let mut inv = Inventory {
        nightly_listed: true,
        hourly_listed: true,
        ..Inventory::default()
    };
    let mut notes = Notes::lost();
    let mut before = Verdicts::new();
    // Forty thousand items, each with a copy due to go, and a newer one that is bad and old.
    let checked = |good| Checked {
        good,
        unix: NOW,
        why: (!good).then(|| "\"".repeat(jkbase_backup::report::MAX_WHY)),
        newest_may_be_missing: false,
        whole_store: false,
    };
    for n in 0..40_000 {
        let item = ItemId::random();
        for (days, good) in [(50, false), (45, true), (31, false)] {
            let c = copy(inv.copies.len(), days, item);
            notes.record(Subject::Item(item), &c.name, checked(good));
            inv.copies.push(c);
        }
        inv.markers.push(Marker {
            side: Side::Hourly,
            key: format!("r/{n:0>1000}"),
            version: "\"".repeat(1024),
        });
    }
    let real = inv.copies[90_000].subject;
    notes.since.insert(real, 1);
    before.extend(notes.verdicts());
    let old = (0..FILES + 100_000).map(|_| file(Side::Nightly, 40));
    let young = (0..LISTED - 100_000).map(|_| file(Side::Nightly, 1));
    inv.files = old.chain(young).collect();
    inv.files.sort_unstable_by(|a, b| a.key().cmp(&b.key()));

    let intent = Intent::of(&mut inv, &before, &before, NOW);
    assert!(intent.cut && !inv.copies.iter().any(|c| c.gone));
    let all = intent.versions();
    assert_eq!(all.files.len(), FILES);
    assert!(length(&all.copies) > COPIES - 2000 && length(&all.copies) <= COPIES + 2);
    assert!(length(&all.others) > OTHERS - 4000 && length(&all.others) <= OTHERS + 2);

    let dir = tempfile::tempdir().unwrap();
    let s = crate::sim::setup("http://localhost:1", dir.path());
    let mut plan = rules::plan(&inv, &before, NOW);
    let (alerts, more) = alerts::about_copies(&inv, &plan, &notes, NOW);
    assert_eq!(alerts.len(), alerts::MOST);
    let more = more.unwrap();
    assert!(
        more.contains("120000 alerts") && more.contains("40000 have no new copy"),
        "{more}"
    );
    let about =
        |a: &Alert, s: Subject| matches!(a, Alert::BadCopy { subject, .. } if *subject == s);
    assert!(alerts[..3].iter().any(|a| about(a, real)));

    let worst = "\"".repeat(3000);
    let said = Said {
        deletion: Some(Deletion::Blocked(vec![worst.clone(); 1000])),
        alerts,
        problems: vec![worst.clone(); 1000],
        email: Some(Email {
            subject: String::new(),
            body: "\"".repeat(16 << 10),
        }),
    };
    // As after a run cut off: what that one deleted, what this one did, and what isn't sure.
    let names = Names {
        copies: all.copies.clone(),
        files: all.files.iter().map(|_| ObjectId::random()).collect(),
        hourly_files: vec![],
        others: all.others.clone(),
    };
    let twice = names.clone().join(Names {
        files: names.files.iter().map(|_| ObjectId::random()).collect(),
        ..names
    });
    let there = (&inv, &plan, &notes);
    let (r, problems) = report(
        &s,
        there,
        said.clone(),
        twice.clone(),
        all.clone(),
        (1, NOW),
    );
    r.sign(&s.signing).unwrap();
    // One file too many: the list goes, and nothing else.
    assert!(
        r.listed.is_none()
            && problems
                .iter()
                .any(|p| p.contains("than a report can list"))
    );
    assert_eq!((r.gone.len(), r.deleting.files.len()), (2 * FILES, FILES));
    assert_eq!(r.gone_copies.len(), 2 * all.copies.len());
    let of = |i: usize| inv.copies[i].name.clone();
    assert!(r.verdicts.iter().any(|v| v.copy == of(90_001) && v.good));
    assert!(problems.iter().any(|p| p.contains("verdicts are left out")));

    // As many as can be listed: the largest report there is.
    let mut left = 0;
    inv.files.retain(|_| {
        left += 1;
        left <= LISTED
    });
    plan.items.retain(|s, _| *s == real);
    let there = (&inv, &plan, &notes);
    let (full, _) = report(&s, there, said, twice, all, (1, NOW));
    assert_eq!(full.listed.as_ref().unwrap().len(), LISTED);
    let mut most = Count(0);
    serde_json::to_writer(&mut most, &full).unwrap();
    let most = most.0 + VERDICTS;
    assert!((most as u64) < MAX_REPORT, "{most} bytes");
}

/// Two names that differ only after what a report has room for stay apart.
#[test]
fn long_names_are_told_apart() {
    let long = "x".repeat(1024);
    let (a, b) = (format!("{long}a"), format!("{long}b"));
    let (a, b) = (label(&long, &a), label(&long, &b));
    assert!(a != b && a.len() <= jkbase_backup::report::MAX_LINE);
}

/// A listing cut short says nothing about what went: it is carried on to the next run.
#[test]
fn what_went_is_settled_by_a_whole_listing_only() {
    let (gone, there) = (copy(1, 40, ItemId::random()), copy(2, 40, ItemId::random()));
    let mut inv = Inventory {
        nightly_listed: true,
        copies: vec![there.clone()],
        ..Inventory::default()
    };
    let before = Versions {
        copies: vec![gone.name.clone(), there.name],
        files: FileIds::new([ObjectId::random()]),
        ..Versions::default()
    };
    let (told, left) = settle(before.clone(), &inv, Some(NOW));
    assert!(told.is_empty() && left == before);
    inv.hourly_listed = true;
    // Nor does one read by a wrong clock.
    let (told, left) = settle(before.clone(), &inv, None);
    assert!(told.is_empty() && left == before);
    let (told, left) = settle(before, &inv, Some(NOW));
    assert_eq!(
        (told.copies.clone(), told.count()),
        (vec![gone.name], [1, 1, 0])
    );
    assert!(left.is_empty());
}

/// Records and notes that are listed and weren't served: neither gone nor there.
#[test]
fn what_was_not_served_stays_unsure() {
    let name = copy(1, 40, ItemId::random()).name;
    let note = CopyName {
        record: "t/1".into(),
        version_id: "v".into(),
    };
    let inv = Inventory {
        nightly_listed: true,
        hourly_listed: true,
        unfetched: vec![name.clone(), note],
        ..Inventory::default()
    };
    let before = Versions {
        copies: vec![name],
        others: vec!["t/1@v".into()],
        ..Versions::default()
    };
    let (told, left) = settle(before.clone(), &inv, Some(NOW));
    assert!(told.is_empty() && left == before);
}

/// Of a file told by its id alone, another version there says nothing if it could be the one
/// meant; one too young for that shows that the one meant has gone. As many as fit are told.
#[test]
fn a_name_used_again_does_not_hide_what_went() {
    let mut inv = Inventory {
        nightly_listed: true,
        hourly_listed: true,
        ..Inventory::default()
    };
    let (old, both, new) = (
        file(Side::Nightly, 40),
        file(Side::Nightly, 40),
        file(Side::Nightly, 1),
    );
    let mut again = both.clone();
    again.at = listed("w", 1);
    let hourly = file(Side::Hourly, 1);
    inv.files = vec![old, both, again, new.clone(), hourly.clone()];
    inv.files.sort_unstable_by(|a, b| a.key().cmp(&b.key()));
    let of = |side| {
        let files = inv.files.iter().filter(move |f| f.side == side);
        FileIds::new(files.map(|f| f.id))
    };
    let before = Versions {
        files: of(Side::Nightly),
        hourly_files: of(Side::Hourly),
        ..Versions::default()
    };
    let (told, left) = settle(before, &inv, Some(NOW));
    let line = |f: &FileVersion| format!("{}: an earlier version", names::object(&f.id));
    assert_eq!(told.others, [line(&new), line(&hourly)]);
    assert_eq!((told.count(), left.is_empty()), ([0, 0, 2], true));

    let many = 100_000;
    inv.files = (0..many).map(|_| file(Side::Nightly, 1)).collect();
    inv.files.sort_unstable_by(|a, b| a.key().cmp(&b.key()));
    let mut left = Versions {
        files: FileIds::new(inv.files.iter().map(|f| f.id)),
        ..Versions::default()
    };
    let (mut told, mut runs) = (0, 0);
    while !left.is_empty() {
        let (some, rest) = settle(left, &inv, Some(NOW));
        assert!(lengths(&some.others) <= OTHERS);
        (told, runs, left) = (told + some.others.len(), runs + 1, rest);
    }
    assert!(told == many && runs > 1, "{told} in {runs}");
}

/// What has gone isn't counted, and a listing cut short counts nothing.
#[test]
fn what_is_kept_is_counted_of_whole_listings_only() {
    let item = ItemId::random();
    let gone = CopyView {
        gone: true,
        ..copy(1, 40, item)
    };
    let mut inv = Inventory {
        nightly_listed: true,
        hourly_listed: true,
        copies: vec![gone, copy(2, 1, item)],
        files: vec![file(Side::Nightly, 1), file(Side::Hourly, 1)],
        ..Inventory::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let s = crate::sim::setup("http://localhost:1", dir.path());
    let kept = |inv: &Inventory| {
        let (notes, plan) = (Notes::lost(), rules::plan(inv, &Verdicts::new(), NOW));
        let (none, sure) = (Names::default(), Versions::default());
        let there = (inv, &plan, &notes);
        report(&s, there, Said::default(), none, sure, (1, NOW))
            .0
            .kept
    };
    let held = |copies, files, bytes| Held {
        copies,
        files,
        bytes,
    };
    let all = Kept {
        nightly: held(1, 1, 2),
        hourly: held(0, 1, 1),
    };
    assert_eq!(kept(&inv), Some(all));
    inv.hourly_listed = false;
    assert_eq!(kept(&inv), None);
}

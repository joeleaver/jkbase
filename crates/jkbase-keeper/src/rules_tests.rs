//! Each rule on its own, then the main one for any inventory at all.

use super::*;
use crate::checker::CopyKind;
use crate::view::{ListState, ListView, Listed, Lock, NoteView, Unreadable};
use jkbase_backup::{ItemId, ItemKind};
use jkbase_seal::ObjectId;
use proptest::prelude::*;

pub const NOW: u64 = 20_000 * DAY;

fn listed(uploaded: u64, until: u64) -> Listed {
    Listed {
        version: "v".into(),
        uploaded,
        size: 1,
        lock: Lock {
            until,
            compliance: true,
        },
    }
}

/// An inventory written by hand: ages in days, locks as first set by the bucket.
#[derive(Default)]
pub struct Make {
    pub inv: Inventory,
    pub verdicts: Verdicts,
}

impl Make {
    fn file(&mut self, side: Side, age: u64) -> u32 {
        let up = NOW - age * DAY;
        self.inv.files.push(FileVersion {
            side,
            id: ObjectId::random(),
            at: listed(up, up + side.days() * DAY),
            gone: false,
        });
        self.inv.files.len() as u32 - 1
    }

    fn copy(&mut self, side: Side, item: ItemId, age: u64, good: Option<bool>) -> u32 {
        let main = self.file(side, age);
        let up = NOW - age * DAY;
        let n = self.inv.copies.len() as u32;
        let name = CopyName {
            record: format!("r/{n}"),
            version_id: "v".into(),
        };
        let ever_good = good == Some(true);
        let known = Known {
            good,
            ever_good,
            ..Known::default()
        };
        self.verdicts.insert(name.clone(), known);
        self.inv.copies.push(CopyView {
            side,
            name,
            at: listed(up, up + side.days() * DAY),
            subject: Subject::Item(item),
            kind: CopyKind::Item(ItemKind::Files),
            owner: None,
            misplaced: false,
            main: Some(main),
            files: vec![main],
            lists: vec![],
            missing: 0,
            late: false,
            discarded: false,
            uncheckable: false,
            gone: false,
        });
        n
    }

    pub fn nightly(&mut self, item: ItemId, age: u64, good: Option<bool>) -> u32 {
        self.copy(Side::Nightly, item, age, good)
    }

    fn note(&mut self, item: ItemId, age: u64) {
        let up = NOW - age * DAY;
        self.inv.notes.push(NoteView {
            key: format!("t/{}", self.inv.notes.len()),
            at: listed(up, up + 30 * DAY),
            item,
            gone: false,
        });
    }

    fn plan(&self) -> Plan {
        plan(&self.inv, &self.verdicts, NOW)
    }
}

#[test]
fn a_copy_goes_at_thirty_days_and_not_a_second_sooner() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let old = m.nightly(item, 30, Some(true));
    m.nightly(item, 1, Some(true));
    assert_eq!(m.plan().due_copies, [old]);
    assert!(plan(&m.inv, &m.verdicts, NOW - 1).due_copies.is_empty());
    // Nor while its lock runs, whatever its age.
    m.inv.copies[old as usize].at.lock.until = NOW + 1;
    assert!(m.plan().due_copies.is_empty());
}

#[test]
fn an_hourly_copy_goes_at_two_days_and_is_never_extended() {
    let (mut m, item) = (Make::default(), ItemId::random());
    m.nightly(item, 0, Some(true));
    let old = m.copy(Side::Hourly, item, 2, None);
    let new = m.copy(Side::Hourly, item, 1, None);
    let nightly_file = m.file(Side::Nightly, 40);
    m.inv.copies[new as usize].files.push(nightly_file);
    let p = m.plan();
    assert_eq!(p.due_copies, [old]);
    assert!(p.extend_copies.is_empty() && p.extend_files.is_empty());
    // But what it names is safe while it is there.
    assert!(!p.due_files.contains(&nightly_file));
}

#[test]
fn the_newest_good_copy_is_kept_however_old() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let older = m.nightly(item, 900, Some(true));
    let good = m.nightly(item, 800, Some(true));
    let bad = m.nightly(item, 40, Some(false));
    let unchecked = m.nightly(item, 35, None);
    let p = m.plan();
    assert_eq!(p.keep[good as usize], Some(Keep::Always));
    assert_eq!(p.due_copies, [older, bad, unchecked]);
    assert!(p.extend_copies.contains(&(good, NOW + 30 * DAY)));
}

#[test]
fn while_none_is_good_the_likeliest_are_kept() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let once = m.nightly(item, 90, Some(false));
    let name = m.inv.copies[once as usize].name.clone();
    m.verdicts.get_mut(&name).unwrap().ever_good = true;
    let old = m.nightly(item, 80, Some(false));
    let not_bad = m.nightly(item, 70, None);
    let newest = m.nightly(item, 60, Some(false));
    let p = m.plan();
    for i in [once, not_bad, newest] {
        assert_eq!(p.keep[i as usize], Some(Keep::Always), "{i}");
    }
    assert_eq!(p.due_copies, [old]);
}

/// Any copy without a verdict may be the only one that restores, so none goes for want of a
/// check: until one is good, or a person gives it up, or for a kind that can't be checked.
#[test]
fn while_none_is_good_no_copy_goes_unjudged() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let first = m.nightly(item, 90, None);
    let bad = m.nightly(item, 80, Some(false));
    let second = m.nightly(item, 70, None);
    let newest = m.nightly(item, 1, None);
    let p = m.plan();
    assert_eq!(p.items[&Subject::Item(item)].held, [first, second, newest]);
    assert_eq!(p.due_copies, [bad]);
    // Its lock is for once its item had its turn.
    assert!(!p.extend_copies.iter().any(|(i, _)| *i == first));
    let name = m.inv.copies[newest as usize].name.clone();
    m.verdicts.get_mut(&name).unwrap().unsure = true;
    assert!(m.plan().extend_copies.contains(&(first, NOW + 30 * DAY)));
    m.inv.copies[first as usize].discarded = true;
    assert_eq!(m.plan().due_copies, [first, bad]);
    m.inv.copies[second as usize].uncheckable = true;
    assert_eq!(m.plan().due_copies, [first, bad, second]);
    // A note ends it like all else, and so does a good copy.
    let (mut m, item) = (Make::default(), ItemId::random());
    let old = m.nightly(item, 90, None);
    m.nightly(item, 80, None);
    m.note(item, 29);
    assert!(m.plan().due_copies.is_empty());
    m.nightly(item, 28, Some(true));
    assert!(m.plan().due_copies.contains(&old));
}

/// A good copy that lost a file since its check is told bad: the one told good is kept with it.
#[test]
fn what_is_told_good_is_kept_beside_newer_ones_told_bad() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let oldest = m.nightly(item, 90, Some(true));
    let unchecked = m.nightly(item, 85, None);
    let older = m.nightly(item, 80, Some(true));
    let bad = m.nightly(item, 75, Some(false));
    let newer = m.nightly(item, 70, Some(true));
    let newest = m.nightly(item, 60, Some(true));
    let lose = |m: &mut Make, i: u32| {
        let name = m.inv.copies[i as usize].name.clone();
        m.verdicts.get_mut(&name).unwrap().lost = true;
        m.plan().due_copies
    };
    assert_eq!(lose(&mut m, newest), [oldest, unchecked, older, bad]);
    assert_eq!(lose(&mut m, newer), [oldest, unchecked, bad]);
    // None is told good any more: as if there were none, and none of the good ones goes, nor the
    // one without a verdict.
    lose(&mut m, older);
    assert_eq!(lose(&mut m, oldest), [bad]);
    let after = m.nightly(item, 50, None);
    let last = m.nightly(item, 40, Some(false));
    let p = m.plan();
    assert_eq!(p.due_copies, [bad]);
    assert_eq!(p.keep[unchecked as usize], Some(Keep::Held));
    for i in [after, last] {
        assert_eq!(p.keep[i as usize], Some(Keep::Always));
    }
    // One of them is told good again: nothing is held for want of a verdict.
    let name = m.inv.copies[older as usize].name.clone();
    m.verdicts.get_mut(&name).unwrap().lost = false;
    assert_eq!(m.plan().due_copies, [oldest, unchecked, bad, after, last]);
}

#[test]
fn locks_go_to_the_day_a_copy_may_go_and_never_past_thirty_days() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let old = m.nightly(item, 10, None);
    let good = m.nightly(item, 5, Some(true));
    // A part both name, first sent long ago.
    let part = m.file(Side::Nightly, 100);
    for c in [old, good] {
        m.inv.copies[c as usize].files.push(part);
    }
    let p = m.plan();
    assert!(p.extend_files.contains(&(part, NOW + 30 * DAY)));
    assert_eq!(p.extend_copies, [(good, NOW + 30 * DAY)]);
    // Without the good one, only for as long as the old one stays... which is as the newest.
    m.inv.copies[good as usize].gone = true;
    let newer = m.nightly(item, 1, Some(true));
    let p = m.plan();
    assert!(p.extend_files.contains(&(part, NOW + 20 * DAY)));
    assert!(!p.extend_copies.iter().any(|(i, _)| *i == old));
    assert!(p.extend_copies.contains(&(newer, NOW + 30 * DAY)));
    // A copy dated in the future gets no more either.
    m.inv.copies[newer as usize].at.uploaded = NOW + 50 * DAY;
    let all = m.plan();
    let files = all.extend_files.iter().map(|e| e.1);
    let most = files.chain(all.extend_copies.iter().map(|e| e.1)).max();
    assert_eq!(most, Some(NOW + MAX_AHEAD));
}

#[test]
fn a_lock_of_the_wrong_kind_is_set_again() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let c = m.nightly(item, 0, Some(true));
    assert!(m.plan().extend_copies.is_empty());
    m.inv.copies[c as usize].at.lock.compliance = false;
    assert_eq!(m.plan().extend_copies, [(c, NOW + 30 * DAY)]);
}

#[test]
fn a_copy_dated_ahead_is_locked_no_further_than_any() {
    let (mut m, item) = (Make::default(), ItemId::random());
    m.nightly(item, 0, Some(true));
    let ahead = m.nightly(item, 0, None);
    let c = &mut m.inv.copies[ahead as usize];
    c.at.uploaded = NOW + 5 * DAY;
    let file = c.files[0];
    c.at.lock.until = NOW;
    m.inv.files[file as usize].at.lock.until = NOW;
    let p = m.plan();
    assert_eq!(p.keep[ahead as usize], Some(Keep::Until(NOW + 35 * DAY)));
    assert_eq!(p.extend_copies, [(ahead, NOW + 30 * DAY)]);
    assert_eq!(p.extend_files, [(file, NOW + 30 * DAY)]);
}

#[test]
fn a_retired_item_goes_thirty_days_after_its_first_note() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let c = m.nightly(item, 40, Some(true));
    let good_other = m.nightly(ItemId::random(), 0, Some(true));
    m.note(item, 29);
    m.note(item, 1);
    let p = m.plan();
    let subject = Subject::Item(item);
    assert_eq!(p.items[&subject].retired, Some(NOW - 29 * DAY));
    assert!(p.due_copies.is_empty() && p.due_notes.is_empty());
    assert!(!p.extend_copies.iter().any(|(i, _)| *i == c));
    m.note(item, 30);
    let p = m.plan();
    assert_eq!(p.due_copies, [c]);
    // The notes stay until the copy has really gone.
    assert!(p.due_notes.is_empty() && !p.due_files.contains(&0));
    m.inv.copies[c as usize].gone = true;
    let p = m.plan();
    assert_eq!(p.due_notes, [2]);
    assert_eq!(p.due_files, [0]);
    assert!(p.due_copies.is_empty() && p.keep[good_other as usize] == Some(Keep::Always));
}

#[test]
fn a_copy_after_the_note_overrules_it() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let good = m.nightly(item, 90, Some(true));
    m.note(item, 50);
    // Bad, hourly or misplaced: whatever it is, something still makes copies.
    let late = m.copy(Side::Hourly, item, 45, None);
    let p = m.plan();
    let of = &p.items[&Subject::Item(item)];
    assert!(of.retired.is_none() && of.note_ignored);
    assert_eq!(p.keep[good as usize], Some(Keep::Always));
    // It outlives the note it overrules: without it the note would hold again.
    assert_eq!(p.keep[late as usize], Some(Keep::Always));
    assert_eq!(p.due_notes, [0]);
    m.inv.notes[0].gone = true;
    let p = m.plan();
    assert_eq!(p.due_copies, [late]);
    assert_eq!(p.keep[good as usize], Some(Keep::Always));
}

#[test]
fn an_overruled_note_does_not_shorten_a_later_ones_days() {
    let (mut m, item) = (Make::default(), ItemId::random());
    let last = m.nightly(item, 40, Some(true));
    m.note(item, 31);
    let late = m.copy(Side::Hourly, item, 25, None);
    m.note(item, 20);
    m.inv.notes[0].at.lock.until = NOW + DAY;
    let p = m.plan();
    let of = &p.items[&Subject::Item(item)];
    assert_eq!(of.retired, Some(NOW - 20 * DAY));
    // Without the late copy the first note, 31 days old, would hold: and the last copy go today.
    assert_eq!(p.keep[late as usize], Some(Keep::Always));
    assert!(p.due_copies.is_empty() && p.due_notes.is_empty());
    assert!(p.extend_copies.is_empty());
    m.inv.notes[0].at.lock.until = NOW;
    assert_eq!(m.plan().due_notes, [0]);
    m.inv.notes[0].gone = true;
    let p = m.plan();
    assert_eq!(p.due_copies, [late]);
    assert_eq!(p.keep[last as usize], Some(Keep::Until(NOW + 10 * DAY)));
}

#[test]
fn a_note_for_an_unknown_item_touches_nothing() {
    let mut m = Make::default();
    let control = m.nightly(ItemId::random(), 90, Some(true));
    m.inv.copies[control as usize].subject = Subject::ControlStore;
    m.note(ItemId::random(), 40);
    let p = m.plan();
    assert_eq!(p.items.len(), 1);
    assert!(p.items[&Subject::ControlStore].retired.is_none());
    assert!(p.due_copies.is_empty());
    assert_eq!(p.due_notes, [0]);
}

#[test]
fn a_file_goes_only_when_no_listed_copy_names_it() {
    let (mut m, item) = (Make::default(), ItemId::random());
    m.nightly(item, 0, Some(true));
    let old = m.nightly(item, 60, Some(false));
    let own = m.inv.copies[old as usize].files[0];
    let in_list = m.file(Side::Nightly, 60);
    let loose = m.file(Side::Nightly, 60);
    let young = m.file(Side::Nightly, 29);
    m.inv.files[young as usize].at.lock.until = 0;
    m.inv.lists.push(ListView {
        files: vec![in_list],
        missing: 0,
        state: ListState::Read,
    });
    m.inv.copies[old as usize].lists.push(0);
    let p = m.plan();
    assert_eq!(p.due_copies, [old]);
    assert_eq!(p.due_files, [loose]);
    m.inv.copies[old as usize].gone = true;
    assert_eq!(m.plan().due_files, [own, in_list, loose]);
    m.inv.files[loose as usize].at.lock.until = NOW + 1;
    assert_eq!(m.plan().due_files, [own, in_list]);
}

#[test]
fn whatever_is_unclear_blocks_deletion() {
    let mut m = Make::default();
    let c = m.nightly(ItemId::random(), 1, Some(true));
    let blocks = |m: &Make| blocks(&m.inv, &m.verdicts, NOW).len();
    assert_eq!(blocks(&m), 0);
    let with = |change: &dyn Fn(&mut Inventory)| {
        let mut other = Make {
            inv: m.inv.clone(),
            verdicts: m.verdicts.clone(),
        };
        change(&mut other.inv);
        blocks(&other)
    };
    let i = c as usize;
    assert_eq!(with(&|v| v.gaps.push("a page".into())), 1);
    assert_eq!(with(&|v| v.copies[i].gone = true), 1);
    assert_eq!(with(&|v| v.copies[i].missing = 1), 1);
    assert_eq!(with(&|v| v.copies[i].at.uploaded = NOW + 601), 1);
    assert_eq!(with(&|v| v.files[0].at.uploaded = NOW + 601), 1);
    let unreadable = |discarded| Unreadable {
        side: Side::Nightly,
        key: "r/x".into(),
        at: listed(NOW - 40 * DAY, 0),
        why: "junk".into(),
        discarded,
        unfetched: false,
        gone: false,
    };
    assert_eq!(with(&|v| v.unreadable.push(unreadable(false))), 1);
    assert_eq!(with(&|v| v.unreadable.push(unreadable(true))), 0);
    m.inv.unreadable = vec![unreadable(false), unreadable(true)];
    assert_eq!(m.plan().due_unreadable, [1]);
    // One nobody could fetch may be a sound copy's.
    m.inv.unreadable[1].unfetched = true;
    assert!(m.plan().due_unreadable.is_empty());
}

/// What an unreadable part list names is unknown, so it stops deletion whatever its copy's
/// verdict: a damaged one until it was found so for a week, any other until a person gives its
/// copy up.
#[test]
fn an_unreadable_part_list_blocks_until_its_end() {
    let damaged = || ListState::Damaged("junk".into());
    let unknown = || ListState::Unknown("junk".into());
    let unfetched = || ListState::Unfetched("no".into());
    let looks = |since, times| {
        Some(Looks {
            since,
            last: NOW,
            times,
        })
    };
    let week = looks(NOW - UNREAD_WAIT, UNREAD_LOOKS);
    let short = looks(NOW - UNREAD_WAIT + 1, UNREAD_LOOKS + 9);
    // A month, and nobody looked in between.
    let twice = looks(NOW - 30 * DAY, 2);
    for (state, good, since, discarded, n) in [
        (damaged(), None, None, false, 1),
        (damaged(), Some(false), None, false, 1),
        (damaged(), Some(false), short, false, 1),
        (damaged(), None, twice, false, 1),
        (damaged(), None, week, false, 0),
        (damaged(), None, None, true, 0),
        // Once good: only a person can say that what it lost doesn't matter.
        (damaged(), Some(true), week, false, 1),
        (damaged(), Some(true), week, true, 0),
        (unknown(), Some(false), week, false, 1),
        (unknown(), None, None, true, 0),
        (unfetched(), Some(false), week, false, 1),
        (unfetched(), None, None, true, 0),
        (ListState::Unlisted, None, week, false, 1),
        (ListState::Unlisted, None, week, true, 0),
    ] {
        for side in [Side::Nightly, Side::Hourly] {
            let mut m = Make::default();
            let what = format!("{state:?} {good:?} {since:?} {discarded} {side:?}");
            m.inv.lists.push(ListView {
                files: vec![],
                missing: 0,
                state: state.clone(),
            });
            let c = m.copy(side, ItemId::random(), 1, good) as usize;
            m.inv.copies[c].lists.push(0);
            m.inv.copies[c].discarded = discarded;
            let name = m.inv.copies[c].name.clone();
            m.verdicts.get_mut(&name).unwrap().unread = since;
            let why = blocks(&m.inv, &m.verdicts, NOW);
            assert_eq!(why.len(), n, "{what}: {why:?}");
            assert!(why.iter().all(|w| w.contains(&name.record)), "{why:?}");
            let given_up = unread(&m.inv, &m.verdicts, NOW).given_up;
            let told = state == damaged() && since == week && good.is_none();
            assert_eq!(given_up.len(), usize::from(told), "{what}");
        }
    }
}

/// Runs a minute apart are one look.
#[test]
fn looks_close_together_count_once() {
    let mut l = Looks::first(NOW);
    for minute in 0..100 {
        l.again(NOW + minute * 60);
    }
    assert_eq!((l.since, l.times), (NOW, 1));
    l.again(NOW + LOOKS_APART);
    assert_eq!((l.since, l.times), (NOW, 2));
}

/// However many there are, the report stays short.
#[test]
fn many_unreadable_part_lists_are_counted() {
    let mut m = Make::default();
    m.inv.lists.push(ListView {
        files: vec![],
        missing: 0,
        state: ListState::Damaged("junk".into()),
    });
    for _ in 0..50 {
        let c = m.nightly(ItemId::random(), 1, None) as usize;
        m.inv.copies[c].lists.push(0);
    }
    let why = blocks(&m.inv, &m.verdicts, NOW);
    assert_eq!(why.len(), NAMED + 1);
    assert!(why[NAMED].starts_with("30 more"), "{}", why[NAMED]);
}

/// One copy as the property test makes it up.
#[derive(Debug, Clone)]
struct Any {
    item: usize,
    hourly: bool,
    misplaced: bool,
    age: u64,
    good: Option<bool>,
    ever: bool,
    lock: i64,
    files: Vec<usize>,
    in_list: Vec<usize>,
    /// Its list is damaged, and has been for so many days.
    damaged: Option<u64>,
}

fn any_copy() -> impl Strategy<Value = Any> {
    (
        0..4usize,
        prop::bool::weighted(0.2),
        prop::bool::weighted(0.1),
        0..80u64,
        any::<Option<bool>>(),
        any::<bool>(),
        -40..31i64,
        prop::collection::vec(0..12usize, 0..4),
        (
            prop::collection::vec(0..12usize, 0..4),
            prop::option::weighted(0.05, 0..10u64),
        ),
    )
        .prop_map(
            |(item, hourly, misplaced, age, good, ever, lock, files, (in_list, damaged))| Any {
                item,
                hourly,
                misplaced,
                age,
                good,
                ever,
                lock,
                files,
                in_list,
                damaged,
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    /// For any copies, verdicts, notes and locks: what must be kept is worked out here afresh
    /// from the design's words, and neither it nor any file it names is ever deleted, not even
    /// if the plan is carried out over and over as time goes by.
    #[test]
    fn nothing_a_kept_copy_names_is_ever_deleted(
        copies in prop::collection::vec(any_copy(), 1..12),
        files in prop::collection::vec((0..90u64, -40..31i64), 12),
        notes in prop::collection::vec((0..4usize, 0..80u64), 0..4),
        steps in prop::collection::vec(0..20u64, 1..5),
    ) {
        let items: Vec<ItemId> = (0..4).map(|_| ItemId::random()).collect();
        let at = |days: i64| NOW.checked_add_signed(days * DAY as i64).unwrap();
        let mut m = Make::default();
        for (age, lock) in &files {
            let f = m.file(Side::Nightly, *age);
            m.inv.files[f as usize].at.lock.until = at(*lock);
        }
        for c in &copies {
            let side = if c.hourly { Side::Hourly } else { Side::Nightly };
            let i = m.copy(side, items[c.item], c.age, c.good) as usize;
            let name = m.inv.copies[i].name.clone();
            m.verdicts.get_mut(&name).unwrap().ever_good |= c.ever;
            m.inv.copies[i].misplaced = c.misplaced;
            m.inv.copies[i].at.lock.until = at(c.lock);
            m.inv.copies[i].files.extend(c.files.iter().map(|f| *f as u32));
            m.inv.copies[i].lists.push(m.inv.lists.len() as u32);
            m.inv.lists.push(ListView {
                files: match c.damaged {
                    None => c.in_list.iter().map(|f| *f as u32).collect(),
                    Some(_) => vec![],
                },
                missing: 0,
                state: match c.damaged {
                    None => ListState::Read,
                    Some(_) => ListState::Damaged("junk".into()),
                },
            });
            m.verdicts.get_mut(&name).unwrap().unread =
                c.damaged.map(|days| Looks {
                    since: NOW - days * DAY,
                    last: NOW,
                    times: UNREAD_LOOKS,
                });
        }
        for (item, age) in &notes {
            m.note(items[*item], *age);
        }
        // An item is retired if a note is no older than every copy of it; that never changes,
        // as nothing arrives any more.
        let retired: Vec<Option<u64>> = (0..4).map(|n| {
            let of = copies.iter().filter(|c| c.item == n);
            let newest = of.map(|c| c.age).min()?;
            let holds = notes.iter().filter(|(i, age)| *i == n && *age <= newest);
            holds.map(|(_, age)| NOW - age * DAY).max_by_key(|t| std::cmp::Reverse(*t))
        }).collect();
        let mut now = NOW;
        for step in steps {
            now += step * DAY;
            let mut p = plan(&m.inv, &m.verdicts, now);
            if !blocks(&m.inv, &m.verdicts, now).is_empty() {
                p.due_files.clear();
                p.due_copies.clear();
                p.due_notes.clear();
            }
            // What the design keeps, by a second reckoning.
            let mut must = vec![false; copies.len()];
            for (n, retired) in retired.iter().enumerate() {
                let mut of: Vec<usize> = (0..copies.len())
                    .filter(|i| copies[*i].item == n && !m.inv.copies[*i].gone)
                    .collect();
                of.sort_by_key(|i| (m.inv.copies[*i].at.uploaded, m.inv.copies[*i].name.clone()));
                for i in &of {
                    let days = if copies[*i].hourly { 2 } else { 30 };
                    must[*i] |= m.inv.copies[*i].at.uploaded + days * DAY > now;
                }
                of.retain(|i| !copies[*i].hourly && !copies[*i].misplaced);
                let good = of.iter().rev().find(|i| copies[**i].good == Some(true));
                let stays = retired.is_none_or(|t| t + 30 * DAY > now);
                if let Some(i) = good.or(of.last()) {
                    must[*i] |= stays;
                }
                for i in of.iter().filter(|i| good.is_none() && copies[**i].good.is_none()) {
                    must[*i] |= stays;
                }
            }
            for (i, must) in must.iter().enumerate() {
                if !must {
                    continue;
                }
                prop_assert!(!p.due_copies.contains(&(i as u32)), "copy {i}");
                // Also what a damaged list names, though the plan can't know it: until its week
                // is over, and for a copy that was ever good without end.
                let c = &copies[i];
                let once = c.ever || c.good == Some(true);
                let waited = c.damaged.is_some_and(|d| NOW - d * DAY + 7 * DAY <= now);
                let hidden = c.in_list.iter().filter(|_| once || !waited);
                let named = m.inv.named_by(&m.inv.copies[i]);
                for f in named.chain(hidden.map(|f| *f as u32)) {
                    prop_assert!(!p.due_files.contains(&f), "file {f} of copy {i}");
                    prop_assert!(!m.inv.files[f as usize].gone);
                }
            }
            // Nothing locked goes, no lock goes past 30 days, and no retired item's is touched.
            for f in &p.due_files {
                prop_assert!(m.inv.files[*f as usize].at.lock.until <= now);
            }
            for (i, until) in &p.extend_copies {
                prop_assert!(*until <= now + 30 * DAY);
                prop_assert!(retired[copies[*i as usize].item].is_none());
            }
            for (_, until) in &p.extend_files {
                prop_assert!(*until <= now + 30 * DAY);
            }
            for (f, until) in &p.extend_files {
                m.inv.files[*f as usize].at.lock.until = *until;
            }
            for (c, until) in &p.extend_copies {
                m.inv.copies[*c as usize].at.lock.until = *until;
            }
            for f in p.due_files {
                m.inv.files[f as usize].gone = true;
            }
            for c in p.due_copies {
                m.inv.copies[c as usize].gone = true;
            }
            for n in p.due_notes {
                m.inv.notes[n as usize].gone = true;
            }
        }
    }
}

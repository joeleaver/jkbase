//! Who gets the day's checks, and in what order. Customers' copies can hang, and a customer may
//! have any number of them, so the schedule must give, whatever they hold:
//!
//! 1. **The control store is checked daily,** before anything else.
//! 2. **An owner waits for turns of other owners, never for their items.** All owners stand in one
//!    line. A turn is one part in [`TURNS`] of the day's hours or bytes, and what was under way at its
//!    end; then its owner goes to the back. Who is new joins at the back, so nobody gets in front.
//! 3. **Everything gets its turn.** An owner's items go by how long they have waited. What needs
//!    more than a quarter of a day keeps its owner's place, and its own before the owner's others. The first in line
//!    each day has the whole day, a file larger than it included, and always goes to the back
//!    afterwards. So the line moves by one or more a day, whatever is in it.
//! 4. **No time is left while something is due:** what was set aside gets the rest of the day.
//! 5. **What had no turn is told,** with since when ([`crate::alerts::overdue`]).
//!
//! **The bound.** An owner stands in line at most twice ([`Spot`]). So with `A` other owners who
//! have something due, a turn comes within `2 * A + 2` days at the very worst, when each of
//! theirs takes a whole day. That is the owner's turn, not a given copy's: an item whose own copies
//! were lost and are whole again gives its turns to those too, one a week before its newest, and may
//! change places as they hang. So its newest copy can wait longer than that, but not for good:
//! every turn moves the item on. A database that hangs takes ten minutes and a second for every
//! 2 MiB, twice a turn at the most: with small ones ten owners or more have their turn in the
//! default six hours. How many projects or databases any of them has is in neither.
//!
//! Only the server knows whose an item is, and says so in its records. An item without an owner
//! is one of its own: then it is items that stand in line. Accounts aren't counted against
//! anyone, so one person with many is many owners, as in the server's own turns.

use crate::due;
use crate::losses;
use crate::notes::Notes;
use crate::rules::Item;
use crate::view::Inventory;
use jkbase_backup::OwnerId;
use jkbase_backup::report::Subject;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// Turns in a day, if none runs over.
pub const TURNS: u32 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Owner {
    /// The control store.
    Platform,
    Tenant(OwnerId),
    /// Of an item whose records name no owner.
    Item(Subject),
}

/// Where an owner stands in line: once with its items whose last check came to nothing, and once
/// with the others. The first have a quarter of the day's hours between them until all others had
/// their turn, as each costs ten minutes and more, every day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spot {
    pub owner: Owner,
    pub stuck: bool,
}

/// One spot's items to check, next first.
#[derive(Debug)]
pub struct Entry {
    pub spot: Spot,
    pub items: VecDeque<Subject>,
}

pub fn owner(inv: &Inventory, subject: Subject, item: &Item) -> Owner {
    if subject == Subject::ControlStore {
        return Owner::Platform;
    }
    let mut named = item.copies.iter().rev();
    let named = named.find_map(|i| inv.copies[*i as usize].owner);
    named.map_or(Owner::Item(subject), Owner::Tenant)
}

/// Today's line: everything due. Who is new gets a place at its end.
pub fn up(
    inv: &Inventory,
    items: &BTreeMap<Subject, Item>,
    notes: &mut Notes,
    now: u64,
) -> VecDeque<Entry> {
    let mut spots: BTreeMap<Spot, Vec<(u64, Subject)>> = BTreeMap::new();
    for (subject, item) in items {
        let Some(next) = losses::next(inv, item, notes, now) else {
            continue;
        };
        let owner = owner(inv, *subject, item);
        let stuck = owner != Owner::Platform && due::stuck(inv, item, notes, now, next);
        let spot = Spot { owner, stuck };
        let came = item.copies.first();
        let came = came.map_or(now, |i| inv.copies[*i as usize].at.uploaded);
        let waiting = notes.tried.get(subject).copied().unwrap_or(came);
        spots.entry(spot).or_default().push((waiting, *subject));
    }
    let mut line = Vec::new();
    for (spot, mut items) in spots {
        items.sort_unstable();
        let place = notes.line.get(&spot).copied().unwrap_or(u64::MAX);
        let waiting = items.first().map(|i| i.0);
        let items = items.into_iter().map(|i| i.1).collect();
        let entry = Entry { spot, items };
        line.push(((spot.owner != Owner::Platform, place, waiting), entry));
    }
    line.sort_by_key(|(place, _)| *place);
    let line: VecDeque<Entry> = line.into_iter().map(|(_, e)| e).collect();
    for e in &line {
        if !notes.line.contains_key(&e.spot) {
            to_back(notes, e.spot);
        }
    }
    line
}

/// Send `spot` to the back of the line. Returns the place it had.
pub fn to_back(notes: &mut Notes, spot: Spot) -> Option<u64> {
    notes.places += 1;
    notes.line.insert(spot, notes.places)
}

/// Those set aside, in their order, but those that hang after the others.
pub fn again(mut aside: Vec<(Spot, Subject)>) -> VecDeque<Entry> {
    aside.sort_by_key(|(spot, _)| spot.stuck);
    let mut line: Vec<Entry> = Vec::new();
    let mut places = HashMap::new();
    for (spot, subject) in aside {
        let n = *places.entry(spot).or_insert(line.len());
        if n == line.len() {
            let items = VecDeque::new();
            line.push(Entry { spot, items });
        }
        line[n].items.push_back(subject);
    }
    line.into()
}

/// Forget the places of owners who have nothing there any more.
pub fn follow(notes: &mut Notes, inv: &Inventory, items: &BTreeMap<Subject, Item>) {
    let owners: HashSet<Owner> = items.iter().map(|(s, i)| owner(inv, *s, i)).collect();
    notes.line.retain(|spot, _| owners.contains(&spot.owner));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{self, tests::Make};
    use jkbase_backup::ItemId;

    /// However many items an owner has, the others wait for one turn of it.
    #[test]
    fn an_owners_items_have_one_place_and_a_turn_sends_it_to_the_back() {
        let (mut m, mut notes) = (Make::default(), Notes::lost());
        let [many, one] = ["many", "one"].map(OwnerId::of);
        for (owner, age) in [(many, 3), (many, 3), (many, 3), (one, 1)] {
            let i = m.nightly(ItemId::random(), age, None);
            m.inv.copies[i as usize].owner = Some(owner);
        }
        let items = rules::items(&m.inv, &notes.verdicts());
        let mut up = || {
            let line = up(&m.inv, &items, &mut notes, rules::tests::NOW);
            let first = line[0].spot;
            to_back(&mut notes, first);
            let of = |e: &Entry| (e.spot.owner, e.items.len());
            line.iter().map(of).collect::<Vec<_>>()
        };
        let (many, one) = ((Owner::Tenant(many), 3), (Owner::Tenant(one), 1));
        assert_eq!(up(), [many, one]);
        assert_eq!(up(), [one, many]);
        assert_eq!(up(), [many, one]);
    }
}

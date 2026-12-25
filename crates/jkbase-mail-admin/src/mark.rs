//! What an account in the VM says of itself, in its description: whose it is, and the last it heard
//! of its mailbox being deleted.
//!
//! **THE RULE: an account is destroyed only while it carries, itself, the very deletion of its own
//! mailbox that the host says is over.** `Run::destroy` is the one place that destroys any, and it
//! asks the VM for this again right before. (The probe's account is no mailbox's: [`crate::probe`].)
//!
//! The host's store alone can't be trusted with it: put back from an older copy, it knows deletions
//! that were undone since, and nothing in it says so. So the account remembers. Each deletion of a
//! mailbox has a number, higher than those before it; the account keeps the highest it heard of,
//! and whether that one was undone, and never goes back to a lower one. An undone deletion is
//! *remembered*, not wiped off: an account with no mark looks like one that hasn't heard yet, and an
//! older store would mark it again.

/// The number is the deletion's: see [`crate::Wanted::deletion`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    /// It never heard of a deletion.
    Unmarked,
    Deleted(u64),
    /// This one was undone, and with it all before.
    Undone(u64),
    /// None that we write.
    Unreadable,
}

impl Mark {
    /// Whether deletion `n` may be news to an account with this mark. If not, the account knows of a
    /// later one, or that `n` was undone: the host's store is older than the VM.
    pub fn allows(self, n: u64) -> bool {
        n > 0
            && match self {
                Self::Unmarked => true,
                Self::Deleted(known) => known <= n,
                Self::Undone(known) => known < n,
                Self::Unreadable => false,
            }
    }

    /// The mark of a mailbox that isn't deleted, `undone` being the last it came back from.
    pub fn when_live(self, undone: u64) -> Self {
        let known = match self {
            Self::Deleted(n) | Self::Undone(n) => n,
            Self::Unmarked | Self::Unreadable => 0,
        };
        match known.max(undone) {
            0 => Self::Unmarked,
            n => Self::Undone(n),
        }
    }
}

/// The description of mailbox `id`'s account.
pub(crate) fn describe(id: &str, mark: Mark) -> String {
    match mark {
        Mark::Deleted(n) => format!("jkbase {id} deleted {n}"),
        Mark::Undone(n) => format!("jkbase {id} undeleted {n}"),
        Mark::Unmarked | Mark::Unreadable => format!("jkbase {id}"),
    }
}

/// The mailbox a description names, known or not, and its mark. `None` if it names none.
pub(crate) fn read(description: &str) -> Option<(&str, Mark)> {
    let said = description.strip_prefix("jkbase ")?;
    let (id, mark) = match said.split_once(' ') {
        Some((id, mark)) => (id, Some(mark)),
        None => (said, None),
    };
    let hex = id.strip_prefix("mb-")?;
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mark = match mark.map(|m| m.split_once(' ').unwrap_or((m, ""))) {
        None => Mark::Unmarked,
        Some((word, n)) => match (word, n.parse()) {
            ("deleted", Ok(n)) => Mark::Deleted(n),
            ("undeleted", Ok(n)) => Mark::Undone(n),
            _ => Mark::Unreadable,
        },
    };
    Some((id, mark))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "mb-0123456789abcdef0123456789abcdef";

    #[test]
    fn a_mark_reads_back_and_only_as_itself() {
        for mark in [Mark::Unmarked, Mark::Deleted(7), Mark::Undone(u64::MAX)] {
            assert_eq!(read(&describe(ID, mark)), Some((ID, mark)));
        }
        for bad in ["deleted", "deleted x", "deleted 7 8", "gone 7", "", " "] {
            let said = format!("jkbase {ID} {bad}");
            assert_eq!(read(&said), Some((ID, Mark::Unreadable)), "{bad:?}");
        }
        for nobody in ["", "jkbase", "jkbase mb-12", "my own", ID] {
            assert_eq!(read(nobody), None, "{nobody:?}");
        }
    }

    #[test]
    fn only_a_later_deletion_is_news() {
        let cases = [
            (Mark::Unmarked, [false, true, true, true]),
            (Mark::Deleted(5), [false, false, true, true]),
            (Mark::Undone(5), [false, false, false, true]),
            (Mark::Unreadable, [false; 4]),
        ];
        for (mark, should) in cases {
            assert_eq!([0, 4, 5, 6].map(|n| mark.allows(n)), should, "{mark:?}");
        }
        // Whatever the store says, the number never falls.
        assert_eq!(Mark::Deleted(5).when_live(0), Mark::Undone(5));
        assert_eq!(Mark::Undone(5).when_live(3), Mark::Undone(5));
        assert_eq!(Mark::Undone(5).when_live(8), Mark::Undone(8));
        assert_eq!(Mark::Unmarked.when_live(0), Mark::Unmarked);
    }
}

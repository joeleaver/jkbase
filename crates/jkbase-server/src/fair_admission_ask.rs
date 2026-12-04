//! How a request relates to a [`Group`] of reservations (`fair_admission`'s module docs:
//! "Groups and growth").

use std::sync::atomic::{AtomicU64, Ordering};

/// A set of reservations released together, after the requests made from inside it are
/// answered: one build job's own files (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Group(u64);

impl Group {
    /// A group no other has ever been.
    pub fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// How a request relates to a [`Group`] (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ask {
    /// No group.
    #[default]
    Plain,
    /// From inside `Group` without joining it (a job's build VM): the group's holdings are
    /// stuck while it waits.
    Beside(Group),
    /// The growth of `Group` itself: joins it, is served before every tenant queue, and the
    /// group's holdings are stuck while it waits.
    Grow(Group),
}

impl Ask {
    /// The group whose holdings can't come back while this request waits.
    pub(super) fn group(self) -> Option<Group> {
        match self {
            Self::Plain => None,
            Self::Beside(g) | Self::Grow(g) => Some(g),
        }
    }

    /// The group a grant joins.
    pub(super) fn joins(self) -> Option<Group> {
        match self {
            Self::Grow(g) => Some(g),
            _ => None,
        }
    }
}

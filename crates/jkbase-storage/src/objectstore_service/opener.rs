//! Opening a project's store for strangers ([`super::public_files`]). It can take minutes: an index
//! left unclean, by a crash or a restart that couldn't wait for it, is read from end to end. So the
//! address's own threads never do it, nor wait for it: they say that the store isn't open, and it is
//! opened here, on the runtime's blocking pool, once per project however many ask.
//!
//! **No owner keeps another's project from its turn.** Whoever fills indexes until they take long
//! fills those of all its projects, so an owner has [`PER_OWNER`] stores opening at a time, and the
//! rest wait, first asked, first served, before they take anything all owners share. One that waits
//! is a task and no more: no thread, no turn, no write gate. Only projects that exist and have a
//! store get here, so strangers' inventions cost nothing.
//!
//! **No turn is held for long.** [`AT_ONCE`] stores open at once, but one that takes longer than
//! [`LONG_AFTER`] gives its turn to the next and goes on as one of [`LONG_AT_ONCE`]. Only when that
//! many are full too do other owners wait: for that, twenty of them must have two each that take long.
//!
//! The project's own S3 requests need no turn, nor does the sweep. While one of those is opening the
//! store, it is waited for without a turn. Not so the background passes
//! ([`ObjectStoreService::pass_store`]), whose lowered threads would hold the opening gate up for the
//! project's requests: behind one of those an opening keeps its places, as if it did the work itself.
//!
//! What it reads is not charged to the project's disk budget: it is no visitor's doing. It happens
//! once, as the store then stays open; one that fails isn't tried again for a while.

use super::ObjectStoreService;
use jkbase_objectstore::let_go;
use jkbase_proxy::files::Opening;
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedMutexGuard, Semaphore, SemaphorePermit, watch};
use tracing::warn;

/// Together a small part of the blocking pool's 512 threads, which others need.
pub(super) const AT_ONCE: usize = 8;
pub(super) const LONG_AT_ONCE: usize = 32;
const LONG_AFTER: Duration = Duration::from_secs(2);
/// More than one, so that an owner's one large store doesn't keep its small ones waiting.
pub(super) const PER_OWNER: usize = 2;

/// How long one that failed is left alone: nine times as long as it took, within these. A damaged
/// index may be read for minutes before it fails.
const RETRY_AFTER: (Duration, Duration) = (Duration::from_secs(30), Duration::from_secs(600));
/// Nothing is wrong with it: its last user is still closing it.
const RETRY_CLOSING: Duration = Duration::from_secs(1);

/// Whose places a project's opening takes. One without a tenant is its own owner.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Owner {
    Tenant(String),
    Project(String),
}

struct Owned {
    turns: Arc<Semaphore>,
    /// By project: being opened, waiting for it, or failed a moment ago.
    projects: HashMap<String, Opening>,
}

pub(super) struct Opener {
    turns: Semaphore,
    long: Semaphore,
    /// Only owners with a project in it. By owner first: a name that changes hands meanwhile
    /// doesn't wait in its old owner's queue.
    under_way: Mutex<HashMap<Owner, Owned>>,
}

impl Default for Opener {
    fn default() -> Self {
        Self {
            turns: Semaphore::new(AT_ONCE),
            long: Semaphore::new(LONG_AT_ONCE),
            under_way: Mutex::default(),
        }
    }
}

impl Opener {
    fn under_way(&self) -> MutexGuard<'_, HashMap<Owner, Owned>> {
        self.under_way
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn done(&self, owner: &Owner, project: &str) {
        let mut all = self.under_way();
        if let Some(its) = all.get_mut(owner) {
            its.projects.remove(project);
            if its.projects.is_empty() {
                all.remove(owner);
            }
        }
    }
}

/// The right to open one store now. All of it is given back when dropped.
struct Turn<'a> {
    _of_owner: SemaphorePermit<'a>,
    of_all: SemaphorePermit<'a>,
    opening: OwnedMutexGuard<()>,
}

impl ObjectStoreService {
    /// Open `project`'s store, if there is one and nobody is at it already. It goes on when whoever
    /// asked goes away.
    pub(super) fn open_for_strangers(self: Arc<Self>, project: &str) -> Opening {
        let owner = match self.control.get_project(project) {
            Ok(Some(p)) => match p.tenant_id {
                Some(tenant) => Owner::Tenant(tenant),
                None => Owner::Project(p.id),
            },
            // Deleted since it was looked up: the next look says so.
            Ok(None) => return watch::channel(Some(true)).1,
            Err(e) => {
                let error = format!("{e:#}");
                warn!(project, error, "files address: whose store is it?");
                return watch::channel(Some(false)).1;
            }
        };
        let mut all = self.opener.under_way();
        let its = all.entry(owner.clone()).or_insert_with(|| Owned {
            turns: Arc::new(Semaphore::new(PER_OWNER)),
            projects: HashMap::new(),
        });
        // An error: its task is gone, by a panic.
        let there = its.projects.get(project);
        if let Some(opening) = there.filter(|o| o.has_changed().is_ok()) {
            return opening.clone();
        }
        let (tell, opening) = watch::channel(None);
        its.projects.insert(project.to_string(), opening.clone());
        let turns = its.turns.clone();
        drop(all);
        let project = project.to_string();
        tokio::spawn(async move {
            let (opened, took) = match self.turn_to_open(&project, &turns).await {
                Some(turn) => {
                    let began = Instant::now();
                    (self.open_in_turn(&project, turn).await, began.elapsed())
                }
                None => (Ok(()), Duration::ZERO),
            };
            tell.send_replace(Some(opened.is_ok()));
            if let Err(error) = opened {
                let (least, most) = RETRY_AFTER;
                let wait = match error.kind() {
                    ErrorKind::ResourceBusy => RETRY_CLOSING,
                    _ => (took * 9).clamp(least, most),
                };
                warn!(project, %error, ?wait, "files address: a store can't be opened");
                tokio::time::sleep(wait).await;
            }
            self.opener.done(&owner, &project);
        });
        opening
    }

    /// Wait until `project`'s store may be opened; `None` once somebody else has. The owner's place
    /// comes first: whatever is waited for after that costs nobody but the owner.
    async fn turn_to_open<'a>(&'a self, project: &str, owners: &'a Semaphore) -> Option<Turn<'a>> {
        let of_owner = owners.acquire().await.expect("never closed");
        loop {
            // Whoever is at it needs no turn, so none is held while waiting for them.
            drop(self.opening_gate(project).lock_owned().await);
            if let Some(entry) = self.opened(project) {
                let_go(entry);
                return None;
            }
            let of_all = self.opener.turns.acquire().await.expect("never closed");
            if let Ok(opening) = self.opening_gate(project).try_lock_owned() {
                return Some(Turn {
                    _of_owner: of_owner,
                    of_all,
                    opening,
                });
            }
        }
    }

    async fn open_in_turn(&self, project: &str, turn: Turn<'_>) -> io::Result<()> {
        // Held to the end, so that no delete removes the root meanwhile. Opening a store creates
        // its root, which a stranger's request must not.
        let Some(_gate) = self.gates.try_enter(project) else {
            return Ok(());
        };
        let root = self.data_dir.join("objectstore").join(project);
        if !tokio::fs::try_exists(&root).await? {
            return Ok(());
        }
        let opening = self.open_entry(project, turn.opening);
        tokio::pin!(opening);
        let opened = match tokio::time::timeout(LONG_AFTER, &mut opening).await {
            Ok(opened) => opened,
            Err(_) => tokio::select! {
                opened = &mut opening => opened,
                Ok(_long) = self.opener.long.acquire() => {
                    drop(turn.of_all);
                    opening.await
                }
            },
        };
        opened.map(let_go)
    }
}

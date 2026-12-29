//! What is remembered of the moves of running VMs' disks: which VM hung after one, and how many tenants'
//! did. Every answer in here can only keep a running VM from being moved **to** a copy's device. The way
//! back asks nobody.
//!
//! **No file is touched with the state locked, nor on a thread of the runtime's:** the looks and the way
//! back need the one, everything else the other, and the data directory's disk may stall. A hang counts
//! in memory at once ([`Moves::hung`]); its files follow ([`Moves::keep`]). Only `/proc` is
//! read anywhere, as it is on no disk.

use crate::adoption::{proc_alive_at, proc_starttime};
use jkbase_orch::vm::FcProcess;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{error, info};

/// On a tmpfs, like the marks of lost writes and removed with them: it is for the next server.
pub(crate) const HUNG_MARK: &str = "jkbase-disk-hung";
/// While it is there no running VM is moved. The operator removes it.
const HELD_FILE: &str = "disk-copy-moves-held";
const HELD_TEXT: &str = "\
The disks of running VMs aren't copied while this file exists: after their disk was moved for its nightly
copy, the VMs of several tenants stopped answering. The log names them (\"disk check\"). Disks of sleeping
VMs are copied all the same. Remove this file to go on.
";
/// One night's moves, and those tried again.
const NIGHT: Duration = Duration::from_secs(24 * 60 * 60);
/// Tenants whose VMs hung after a move, in one night.
const ALERT: usize = 2;
const HOLD: usize = 3;
/// Of the tenants that were moved.
const HOLD_SHARE: usize = 5;

/// The guest hung after its disk was moved.
#[derive(Debug)]
pub(crate) struct NoAnswer;

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the VM stopped answering after its disk was moved")
    }
}

impl std::error::Error for NoAnswer {}

/// Its guest wasn't well in time, before the move or after it, and nobody says that it hangs.
#[derive(Debug)]
pub(crate) struct SlowAnswer;

impl std::fmt::Display for SlowAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the VM's disk didn't answer in time")
    }
}

impl std::error::Error for SlowAnswer {}

/// Why a running VM isn't moved for now. Nothing failed, and asleep its disk is copied all the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Refused {
    /// Until it boots anew.
    Hung,
    /// Nor is any other, until the operator says so.
    Held,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Hung => "the VM stopped answering after an earlier move and didn't boot since",
            Self::Held => "running VMs aren't moved while the file disk-copy-moves-held is there",
        })
    }
}

impl std::error::Error for Refused {}

/// What a VM said of its disk before the move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Known {
    Well,
    /// It came back with an error, as a full one does.
    Failed,
    /// It hung already. No move is blamed for that.
    Hung,
    /// The agent answers, but not about the disk.
    Unsaid,
    /// It can't be asked: cut off from the network.
    CutOff,
}

impl Known {
    /// Whether a hang after the move is something new.
    pub(super) fn may_be_blamed(self) -> bool {
        !matches!(self, Self::Hung | Self::CutOff)
    }
}

/// Which way the disk went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Way {
    There,
    Back,
}

type Fc = (u32, u64);

pub(crate) struct Moves {
    marks: PathBuf,
    held: PathBuf,
    /// When this server started, in a process's own terms.
    began: Option<u64>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    hung: HashSet<Fc>,
    /// The last move of each VM that runs still.
    last: HashMap<String, Last>,
    /// The looks after a move that go on, the last one last. One on a copy's device is in here until the VM
    /// is back, if it isn't told before whether it is well there.
    looks: Vec<Open>,
    night: Vec<Move>,
    is_alerted: bool,
    brake: Brake,
    /// Grows with each change of `brake`: a look at the file that began before one says nothing of it.
    changes: u64,
}

struct Last {
    fc: Fc,
    known: Known,
    owner: String,
}

#[derive(Debug, PartialEq, Eq)]
struct Open {
    id: String,
    fc: Fc,
    way: Way,
}

struct Move {
    at: Instant,
    owner: String,
    hung: bool,
    /// Noted with the brake on, so nobody who released it had seen it.
    is_unseen: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Brake {
    #[default]
    Off,
    On,
    /// On, and whoever made it so writes the file: nobody else does, nor looks for it.
    Writing,
    /// The file couldn't be written, so its absence says nothing.
    WithoutFile,
}

/// A hang whose files are to be written.
#[must_use = "a server's restart forgets it"]
pub(super) struct News {
    id: String,
    fc: Fc,
    counts: bool,
    trips: bool,
}

/// How a VM was that is back from a copy's device.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Back {
    pub known: Known,
    /// It came back before it was told whether it was well there. The way back may have healed it.
    pub in_doubt: bool,
}

fn key(fc: &FcProcess) -> Fc {
    (fc.pid, fc.starttime)
}

impl State {
    fn set(&mut self, brake: Brake) {
        self.brake = brake;
        self.changes += 1;
    }

    fn note(&mut self, owner: String, hung: bool) {
        let now = Instant::now();
        self.night.retain(|m| now.duration_since(m.at) < NIGHT);
        self.night.push(Move {
            at: now,
            owner,
            hung,
            is_unseen: self.brake != Brake::Off,
        });
    }

    /// A look after a move begins, unless a hang wouldn't be the move's.
    fn opens(&mut self, id: &str, fc: Fc, known: Known, way: Way) {
        if way == Way::There {
            self.no_more_there(id, fc);
        }
        if known.may_be_blamed() {
            let id = id.into();
            self.looks.push(Open { id, fc, way });
        }
    }

    /// Whether the look after the move there of `id`'s VM went on.
    fn no_more_there(&mut self, id: &str, fc: Fc) -> bool {
        let all = self.looks.len();
        (self.looks).retain(|l| (l.way, l.id.as_str(), l.fc) != (Way::There, id, fc));
        self.looks.len() < all
    }

    /// The operator removed the file.
    fn release(&mut self) {
        self.set(Brake::Off);
        self.is_alerted = false;
        // What was counted before was looked at by whoever removed it.
        self.night.retain(|m| m.is_unseen);
        for m in &mut self.night {
            m.is_unseen = false;
        }
    }

    /// How many tenants' VMs hung after a move, and how many were moved at all.
    fn tenants(&self) -> (usize, usize) {
        let owners = |hung: bool| {
            let of = self.night.iter().filter(|m| m.hung || !hung);
            of.map(|m| &m.owner).collect::<HashSet<_>>().len()
        };
        (owners(true), owners(false))
    }
}

impl Moves {
    /// `marks`: a directory that is emptied with the host's memory.
    pub(crate) fn new(data_dir: &Path, marks: &Path) -> Self {
        Self {
            marks: marks.into(),
            held: data_dir.join(HELD_FILE),
            began: proc_starttime(std::process::id()),
            state: Default::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mark(&self, (pid, starttime): Fc) -> PathBuf {
        self.marks.join(format!("{HUNG_MARK}-{pid}-{starttime}"))
    }

    /// Whether the disk of `fc`'s VM may be moved to a copy's device. Reads files.
    pub(crate) fn may_move(&self, fc: &FcProcess) -> Result<(), Refused> {
        if self.is_marked(fc) {
            return Err(Refused::Hung);
        }
        match self.is_held() {
            true => Err(Refused::Held),
            false => Ok(()),
        }
    }

    /// It hung after a move, and didn't boot since. If nobody can say, it did.
    pub(super) fn is_marked(&self, fc: &FcProcess) -> bool {
        let is_known = self.state().hung.contains(&key(fc));
        is_known || !matches!(self.mark(key(fc)).try_exists(), Ok(false))
    }

    /// The operator says that it goes on by removing the file. If nobody can say whether it is there, it is.
    fn is_held(&self) -> bool {
        let (brake, changes) = {
            let s = self.state();
            (s.brake, s.changes)
        };
        if brake == Brake::Writing {
            return true;
        }
        let there = self.held.try_exists();
        let is_there = !matches!(there, Ok(false));
        let mut s = self.state();
        if s.changes != changes {
            // The look may be of before that. Whoever comes next looks again.
            return is_there || s.brake != Brake::Off;
        }
        match (brake, there) {
            (Brake::On, Ok(false)) => {
                s.release();
                drop(s);
                info!("disk check: running VMs are moved for their copies again");
                false
            }
            (Brake::Off | Brake::WithoutFile, Ok(true)) => {
                s.set(Brake::On);
                true
            }
            _ => is_there || brake != Brake::Off,
        }
    }

    /// The disk of `id`'s VM has left its loop, or may have. `owner`: by whom the brake counts.
    pub(crate) fn moved(&self, id: &str, fc: &FcProcess, known: Known, owner: String) {
        self.forget_the_gone();
        let last = Last {
            fc: key(fc),
            known,
            owner: owner.clone(),
        };
        let mut s = self.state();
        s.last.insert(id.into(), last);
        s.opens(id, key(fc), known, Way::There);
        s.note(owner, false);
    }

    fn forget_the_gone(&self) {
        let mut gone: HashSet<Fc> = {
            let s = self.state();
            let last = s.last.values().map(|l| l.fc);
            let looks = s.looks.iter().map(|l| l.fc);
            last.chain(s.hung.iter().copied()).chain(looks).collect()
        };
        gone.retain(|(pid, began)| !proc_alive_at(*pid, *began));
        let mut s = self.state();
        s.last.retain(|_, l| !gone.contains(&l.fc));
        s.looks.retain(|l| !gone.contains(&l.fc));
        s.hung.retain(|fc| !gone.contains(fc));
    }

    /// What was known of `fc`'s VM before its last move.
    pub(super) fn known(&self, id: &str, fc: &FcProcess) -> Option<Known> {
        let s = self.state();
        s.last.get(id).filter(|l| l.fc == key(fc)).map(|l| l.known)
    }

    /// The VM `id` that runs, if a look after a move of it goes on, and after which.
    pub(super) fn looked_at(&self, id: &str) -> Option<(FcProcess, Way)> {
        let looks: Vec<(Fc, Way)> = {
            let s = self.state();
            let of = s.looks.iter().rev().filter(|l| l.id == id);
            of.map(|l| (l.fc, l.way)).collect()
        };
        // Those of one before it, that another has booted since, may not have ended.
        let mut looks = looks.into_iter();
        let ((pid, starttime), way) = looks.find(|((pid, at), _)| proc_alive_at(*pid, *at))?;
        Some((FcProcess { pid, starttime }, way))
    }

    /// Whether it hung since a move, as far as this server knows.
    pub(super) fn has_hung(&self, fc: &FcProcess) -> bool {
        self.state().hung.contains(&key(fc))
    }

    /// A look after `id`'s move that `way` came to its end.
    pub(super) fn told(&self, id: &str, fc: &FcProcess, way: Way) {
        let (id, fc) = (id.to_string(), key(fc));
        let ended = Open { id, fc, way };
        let mut s = self.state();
        // Only one: a way back in two tries has two.
        if let Some(n) = s.looks.iter().position(|l| *l == ended) {
            s.looks.remove(n);
        }
    }

    /// The disk of `id`'s VM has left a copy's device, or may have. The look after that begins, until
    /// [`Self::told`].
    pub(super) fn back(&self, id: &str, fc: &FcProcess, owner: String) -> Back {
        let mut s = self.state();
        let last = s.last.get(id).filter(|l| l.fc == key(fc));
        // Else nobody asked it before.
        let known = last.map_or(Known::Unsaid, |l| l.known);
        let is_known = last.is_some();
        let in_doubt = s.no_more_there(id, key(fc));
        s.opens(id, key(fc), known, Way::Back);
        if is_known {
            return Back { known, in_doubt };
        }
        // Booted by this server, it woke on the copy's device. Else a server before this one moved it,
        // and nobody knows whether it was well then.
        if self.began.is_some_and(|began| fc.starttime >= began) {
            let last = Last {
                fc: key(fc),
                known,
                owner: owner.clone(),
            };
            s.last.insert(id.into(), last);
            s.note(owner, false);
        }
        Back { known, in_doubt }
    }

    /// `id` hangs since a move. It isn't moved again until it boots anew. `None` if that is known.
    /// Waits for nothing: what it returns is for [`Self::keep`], on a thread that may block.
    pub(super) fn hung(&self, id: &str, fc: &FcProcess) -> Option<News> {
        let mut s = self.state();
        if !s.hung.insert(key(fc)) {
            return None;
        }
        let last = s.last.get(id).filter(|l| l.fc == key(fc));
        // Without one nobody knows whether it was well before.
        let owner = last.map(|l| l.owner.clone());
        let counts = owner.is_some();
        if let Some(owner) = owner {
            s.note(owner, true);
        }
        drop(s);
        Some(News {
            id: id.into(),
            fc: key(fc),
            counts,
            trips: counts && self.count(),
        })
    }

    /// Write down what the next server is to know of a hang. Blocks, for as long as the disk does.
    pub(super) fn keep(&self, news: News) {
        if let Err(e) = std::fs::write(self.mark(news.fc), "") {
            error!(vm = %news.id, error = %e, "disk check: after a restart of the server this VM may be moved again");
        }
        // With the brake on it wasn't weighed, and the operator may have released that since.
        let trips = news.trips || (news.counts && !self.is_held() && self.count());
        if !trips {
            return;
        }
        let written = std::fs::write(&self.held, HELD_TEXT);
        self.state().set(match written {
            Ok(()) => Brake::On,
            Err(_) => Brake::WithoutFile,
        });
        if let Err(e) = written {
            error!(error = %e, "disk check: the brake's file can't be written: held until the server restarts");
        }
    }

    /// Weigh the night's hangs. Whether that puts the brake on: then its file is the caller's to write.
    /// It counts tenants, not persons: one with many VMs that hang counts once, and one with many moves
    /// doesn't hide the rest. The operator is alerted at the one before; sleeping disks go on.
    fn count(&self) -> bool {
        let mut s = self.state();
        let (hung, moved) = s.tenants();
        let alerts = hung >= ALERT && !s.is_alerted;
        s.is_alerted = hung >= ALERT;
        let trips = s.brake == Brake::Off && hung >= HOLD && hung * HOLD_SHARE >= moved;
        if trips {
            s.set(Brake::Writing);
        }
        drop(s);
        if alerts {
            error!(
                tenants = hung,
                of = moved,
                "disk check: VMs of several tenants hang since their disks were moved for a copy"
            );
        }
        if trips {
            error!(tenants = hung, of = moved, file = %self.held.display(),
                "disk check: no running VM is moved for its copy until this file is removed");
        }
        trips
    }
}

#[cfg(test)]
#[path = "moved_tests.rs"]
pub(crate) mod tests;

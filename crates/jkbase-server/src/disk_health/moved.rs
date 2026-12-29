//! What is remembered of the moves of running VMs' disks: which VM hung after one, and how many tenants'
//! did. Every answer in here can only keep a running VM from being moved **to** a copy's device. The way
//! back asks nobody.

use crate::adoption::proc_alive_at;
use anyhow::Result;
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
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    hung: HashSet<Fc>,
    /// The last move of each VM that runs still.
    last: HashMap<String, Last>,
    night: Vec<Move>,
    is_alerted: bool,
    brake: Brake,
}

struct Last {
    fc: Fc,
    known: Known,
    owner: String,
}

struct Move {
    at: Instant,
    owner: String,
    hung: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Brake {
    #[default]
    Off,
    On,
    /// The file couldn't be written, so its absence says nothing.
    OnWithoutFile,
}

fn key(fc: &FcProcess) -> Fc {
    (fc.pid, fc.starttime)
}

impl Moves {
    /// `marks`: a directory that is emptied with the host's memory.
    pub(crate) fn new(data_dir: &Path, marks: &Path) -> Self {
        Self {
            marks: marks.into(),
            held: data_dir.join(HELD_FILE),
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
    pub(crate) fn may_move(&self, fc: &FcProcess) -> Result<()> {
        if self.is_marked(fc) {
            return Err(NoAnswer.into());
        }
        anyhow::ensure!(
            !self.is_held(&mut self.state()),
            "running VMs aren't moved: {} is there",
            self.held.display()
        );
        Ok(())
    }

    /// It hung after a move, and didn't boot since. If nobody can say, it did.
    pub(super) fn is_marked(&self, fc: &FcProcess) -> bool {
        self.state().hung.contains(&key(fc))
            || !matches!(self.mark(key(fc)).try_exists(), Ok(false))
    }

    /// The operator says that it goes on by removing the file. If nobody can say whether it is there, it is.
    fn is_held(&self, s: &mut State) -> bool {
        match (s.brake, self.held.try_exists()) {
            (Brake::OnWithoutFile, Ok(false)) => true,
            (Brake::Off, Ok(false)) => false,
            (Brake::On, Ok(false)) => {
                info!("disk check: running VMs are moved for their copies again");
                s.brake = Brake::Off;
                s.is_alerted = false;
                // What was counted before was looked at by whoever removed it.
                s.night.clear();
                false
            }
            (_, Ok(true) | Err(_)) => {
                s.brake = Brake::On;
                true
            }
        }
    }

    /// The disk of `id`'s VM has left its loop, or may have. `owner`: by whom the brake counts.
    pub(crate) fn moved(&self, id: &str, fc: &FcProcess, known: Known, owner: String) {
        let mut s = self.state();
        s.last.retain(|_, l| proc_alive_at(l.fc.0, l.fc.1));
        s.hung.retain(|(pid, began)| proc_alive_at(*pid, *began));
        let last = Last {
            fc: key(fc),
            known,
            owner: owner.clone(),
        };
        s.last.insert(id.into(), last);
        let now = Instant::now();
        s.night.retain(|m| now.duration_since(m.at) < NIGHT);
        s.night.push(Move {
            at: now,
            owner,
            hung: false,
        });
    }

    /// What was known of `id` before its last move. `None` if this server didn't move it.
    pub(super) fn known(&self, id: &str, fc: &FcProcess) -> Option<Known> {
        let s = self.state();
        s.last.get(id).filter(|l| l.fc == key(fc)).map(|l| l.known)
    }

    /// `id` hangs since a move. It isn't moved again until it boots anew. Whether that is news. Writes
    /// files.
    pub(super) fn hung(&self, id: &str, fc: &FcProcess) -> bool {
        let mut s = self.state();
        if !s.hung.insert(key(fc)) {
            return false;
        }
        let mark = self.mark(key(fc));
        if let Err(e) = std::fs::write(&mark, "") {
            error!(vm = %id, error = %e, "disk check: after a restart of the server this VM may be moved again");
        }
        let last = s.last.get(id).filter(|l| l.fc == key(fc));
        // Without one nobody knows whether it was well before.
        if let Some(owner) = last.map(|l| l.owner.clone()) {
            self.count(&mut s, owner);
        }
        true
    }

    /// By tenant, so that nobody stops the others' copies alone, and nobody's many moves hide the rest.
    fn count(&self, s: &mut State, owner: String) {
        let is_held = self.is_held(s);
        let now = Instant::now();
        s.night.retain(|m| now.duration_since(m.at) < NIGHT);
        s.night.push(Move {
            at: now,
            owner,
            hung: true,
        });
        let owners = |hung: bool| {
            let of = s.night.iter().filter(|m| m.hung || !hung);
            of.map(|m| &m.owner).collect::<HashSet<_>>().len()
        };
        let (hung, moved) = (owners(true), owners(false));
        if hung < ALERT {
            s.is_alerted = false;
        } else if !s.is_alerted {
            s.is_alerted = true;
            error!(
                tenants = hung,
                of = moved,
                "disk check: VMs of several tenants hang since their disks were moved for a copy"
            );
        }
        if is_held || hung < HOLD || hung * HOLD_SHARE < moved {
            return;
        }
        s.brake = match std::fs::write(&self.held, HELD_TEXT) {
            Ok(()) => Brake::On,
            Err(e) => {
                error!(error = %e, "disk check: the brake's file can't be written: held until the server restarts");
                Brake::OnWithoutFile
            }
        };
        error!(tenants = hung, of = moved, file = %self.held.display(),
            "disk check: no running VM is moved for its copy until this file is removed");
    }
}

#[cfg(test)]
#[path = "moved_tests.rs"]
mod tests;

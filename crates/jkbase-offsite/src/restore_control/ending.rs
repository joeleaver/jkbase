//! How a run ended, for the operator: which control store the machine has now, what else is there
//! because of a restore, and what to do next.
//!
//! What this run knows, it recorded as it did it ([`Live`]): a file that is or isn't there has more
//! than one story. What others may have left or taken is looked at when the run ends.

use super::install::{self, LIVE, REPLACED};
use super::{STAGING, disk, hold};
use std::fmt;
use std::path::{Path, PathBuf};

const GUIDE: &str = "docs/restore-control.md";
/// The ending of a run that stopped before it had the data dir to itself.
pub(super) const UNTOUCHED: &str =
    "This run changed nothing. Don't start the server until a restore has finished.";

/// Said when a second signal ends a run while it puts things in place.
pub(super) const HALFWAY: &str = "Stopped halfway, as by a crash. Don't start the server.\n\
    Next: run this again; if it says that a control store is there, with --replace. If you don't, \
    delete control-restore in the data directory: it holds every secret of the platform.\n\
    See docs/restore-control.md, \"If it stops halfway\".";

/// Which control store is the live one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Live {
    /// None: there was none, and the restored one wasn't put there.
    Nothing,
    /// The one there was before this run.
    Old,
    Restored,
}

/// A run that failed. `ending` isn't part of the error: that may quote a forged copy, and must not
/// pass for what the command itself says.
#[derive(Debug)]
pub(crate) struct Failed {
    pub(super) cause: anyhow::Error,
    pub(super) ending: String,
}

/// An error before the machine was looked at.
impl From<anyhow::Error> for Failed {
    fn from(cause: anyhow::Error) -> Self {
        Self {
            cause,
            ending: UNTOUCHED.into(),
        }
    }
}

pub(super) struct Ending {
    live: Live,
    /// A store is live that this run neither found nor made.
    appeared: bool,
    hold: PathBuf,
    hold_up: bool,
    /// It couldn't be removed.
    staging: Option<PathBuf>,
    /// By any run.
    set_aside: Vec<PathBuf>,
    /// Stores kept beside the live one, by any run.
    kept: Vec<PathBuf>,
    /// What this run couldn't take back or find out.
    problems: Vec<String>,
}

impl Ending {
    pub(super) fn look(data: &Path, live: Live, mut problems: Vec<String>) -> Self {
        let there = |p: &Path| p.symlink_metadata().is_ok();
        let hold = hold::path(&data.join("objectstore"));
        let staging = data.join(STAGING);
        let set_aside = disk::set_aside(data).unwrap_or_else(|e| {
            problems.push(format!("looking for {}*: {e:#}", disk::ASIDE));
            Vec::new()
        });
        let kept = install::all_kept(data).unwrap_or_else(|e| {
            problems.push(format!("looking for {REPLACED}*: {e:#}"));
            Vec::new()
        });
        Self {
            live,
            appeared: live == Live::Nothing && there(&data.join(LIVE)),
            hold_up: there(&hold),
            hold,
            staging: Some(staging).filter(|s| there(s)),
            set_aside,
            kept,
            problems,
        }
    }
}

impl fmt::Display for Ending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hold = self.hold.display();
        match self.live {
            Live::Nothing if self.appeared => writeln!(
                f,
                "Nothing is restored. A control store that this run didn't make is here now: a \
                 server was started meanwhile.\n\
                 Next: stop the server and its sockets, and run this again with --replace."
            )?,
            Live::Nothing => writeln!(
                f,
                "Nothing is restored: this machine has no control store. Don't start the server: \
                 it would make an empty one, and delete the files of projects it finds here.\n\
                 Next: run this again, once what stopped it is put right."
            )?,
            Live::Old => writeln!(
                f,
                "Nothing is restored: the control store that was here is still the live one, and \
                 this run didn't change it.\n\
                 Next: to restore, keep the server stopped, and run this again, once what stopped it \
                 is put right."
            )?,
            Live::Restored => writeln!(
                f,
                "The restored control store is in place and whole, but what comes after that didn't \
                 finish. Don't start the server yet.\n\
                 Next: run this again with --replace and the same copy (--version). That is safe, \
                 and prints the report."
            )?,
        }
        if !self.problems.is_empty() {
            writeln!(
                f,
                "Not put right by this run: {}.",
                self.problems.join("; ")
            )?;
        }
        if !self.set_aside.is_empty() {
            writeln!(f, "Files that this run or an earlier one set aside are in:")?;
            for dir in &self.set_aside {
                writeln!(f, "  {}", dir.display())?;
            }
            writeln!(
                f,
                "Nothing deletes them. If a run was cut off, files of projects that belong here may be \
                 among them: put those back before the hold is removed (the guide says how)."
            )?;
        }
        if !self.kept.is_empty() {
            writeln!(
                f,
                "Control stores that this run or an earlier one kept, any of which may have the only \
                 keys to some files, are:"
            )?;
            for store in &self.kept {
                writeln!(f, "  {}", store.display())?;
            }
        }
        if let Some(s) = &self.staging {
            writeln!(
                f,
                "{} is left, with every secret of the platform in it: delete it, or run this \
                 again, which does.",
                s.display()
            )?;
        }
        if self.hold_up {
            writeln!(
                f,
                "{hold} is up: while it is there, a server here deletes nothing from the slow \
                 tier. Leave it until every project's files are restored ({GUIDE}, step 7)."
            )?;
            if self.live == Live::Old {
                writeln!(
                    f,
                    "Remove it sooner only to go on with the control store that is here, and only \
                     if that is this server's real one and its projects' files are all in place."
                )?;
            }
        } else {
            writeln!(
                f,
                "There is no {hold}: a server started here now may delete slow-tier objects that \
                 no index on this machine names."
            )?;
        }
        write!(f, "See {GUIDE}, \"If it stops halfway\".")
    }
}

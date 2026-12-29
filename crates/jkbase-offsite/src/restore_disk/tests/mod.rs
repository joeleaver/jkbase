//! Made-up disks copied off-host by the real job, from a stand-in for the devices; the machine lost
//! but for its control store and keys; and then this command, as typed. No loop is made or asked for.

mod choose;
mod crash;
mod database;
mod free;
mod mail;
mod mail_apart;
mod mail_left;
mod owner;
mod place;
mod refuse;

use super::super::disk_copy::{Outcome, Shared, Turn};
use super::super::disk_stand_in::{MB, Rig, limits, rig};
use super::super::now_unix;
use super::super::restore::interrupt::Interrupt;
use super::super::restore::room::Free;
use super::choose::Kind;
use super::free::{Holders, OpenElsewhere};
use super::mark::{self, Mark};
use jkbase_mail_disk::FileIs;
use super::place::{Places, Step};
use super::rig::*;
use jkbase_backup::{ItemId, ItemKind};
use jkbase_common::vm_paths;
use jkbase_control::store::{BackupCopy, Project, SentObject, SnapshotMeta, Store};
use jkbase_seal::Identity;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

type After = Box<dyn Fn(Step) -> anyhow::Result<()>>;

thread_local! {
    /// What a step does in a run from the command line.
    static AFTER: RefCell<Option<After>> = const { RefCell::new(None) };
    /// The loops on any disk.
    static LOOPS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Whoever is on those loops.
    static HOST: RefCell<free::Host> = const { RefCell::new(free::Host::STRANGERS) };
    /// The images they were asked for.
    static ASKED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    /// Bytes free, if not what there really are.
    static FREE: Cell<Option<u64>> = const { Cell::new(None) };
    /// The file system keeps no birth times.
    static NO_BIRTHS: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn after(s: Step) -> anyhow::Result<()> {
    AFTER.with_borrow(|f| f.as_ref().map_or(Ok(()), |f| f(s)))
}

pub(super) fn loops_on(image: &Path) -> anyhow::Result<Vec<String>> {
    ASKED.with_borrow_mut(|a| a.push(image.into()));
    Ok(LOOPS.with_borrow(Clone::clone))
}

pub(super) fn free(at: &Path) -> anyhow::Result<Free> {
    let real = Free::at(at)?;
    Ok(Free {
        bytes: FREE.get().unwrap_or(real.bytes),
        ..real
    })
}

pub(super) fn born(of: &Metadata) -> Option<FileIs> {
    FileIs::of(of).filter(|_| !NO_BIRTHS.get())
}

/// A machine that lost both disks, each copied once; and what was on them.
async fn lost() -> (New, Vec<u8>, Vec<u8>) {
    let o = old().await;
    let (_, p) = o.copy(P, 1).await;
    let (_, other) = o.copy(OTHER, 2).await;
    (o.lose(), p, other)
}

impl Old {
    /// Lose the machine, disks and all; its control store and keys are on a new one.
    fn lose(self) -> New {
        self.lose_to(tempfile::tempdir().unwrap(), |_| Box::new(free::Fake))
    }
}

impl New {
    /// Run it with `after` done at each step.
    async fn run_after(&self, args: &[&str], stop: &Interrupt, after: After) -> Ran {
        AFTER.set(Some(after));
        let r = self.typed(args, None, stop).await;
        AFTER.set(None);
        r
    }
}

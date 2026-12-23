//! Carrying a plan out: extending locks, deleting exact versions. Every step is worked out anew
//! from the buckets each run, and each request can be repeated, so a crash anywhere costs
//! nothing but the rest of the run.

use crate::clock::Clock;
use crate::config::Setup;
use crate::rules::{self, MAX_AHEAD, Plan, Verdicts};
use crate::scan::{self, client};
use crate::view::{Inventory, Side};
use futures_util::StreamExt;
use jkbase_backup::names;
use jkbase_backup::report::CopyName;
use jkbase_seal::ObjectId;
use std::collections::HashSet;
use std::path::Path;

/// The trial saw no throttling at this many (about 530 a second).
const EXTENDS: usize = 64;
const DELETES: usize = 16;
/// Files deleted between two looks for new records.
const BATCH: usize = 5000;

/// What went, and what didn't.
#[derive(Debug, Default)]
pub struct Done {
    pub extended: u64,
    pub gone_copies: Vec<CopyName>,
    /// Nightly files with a version deleted.
    pub files: Vec<ObjectId>,
    pub deleted_files: u64,
    /// For a person: what the provider refused.
    pub failures: Vec<String>,
    /// Why deletion stopped short, if it did.
    pub blocked: Vec<String>,
}

/// Extend every lock the plan asks for. A lock can't be undone, so its date is checked here
/// once more, whatever the plan says.
pub async fn extend(s: &Setup, inv: &mut Inventory, plan: &Plan, now: u64, done: &mut Done) {
    enum What {
        File(u32),
        Copy(u32),
    }
    let copies = plan.extend_copies.iter().map(|(i, t)| (What::Copy(*i), *t));
    let files = plan.extend_files.iter().map(|(i, t)| (What::File(*i), *t));
    let mut todo: Vec<(What, u64)> = copies.chain(files).collect();
    // A second pass over what failed: a policy change can make the provider refuse for minutes.
    for last in [false, true] {
        let mut failed = Vec::new();
        let mut why = String::new();
        let view = &*inv;
        let results: Vec<_> = {
            let mut sends = futures_util::stream::iter(todo)
                .map(|(what, until)| async move {
                    let (side, key, at) = match what {
                        What::File(i) => {
                            let f = &view.files[i as usize];
                            (f.side, names::object(&f.id), &f.at)
                        }
                        What::Copy(i) => {
                            let c = &view.copies[i as usize];
                            (c.side, c.name.record.clone(), &c.at)
                        }
                    };
                    let r = if side != Side::Nightly || until > now + MAX_AHEAD {
                        Err(format!("{key}: a lock to {until} breaks the rules"))
                    } else {
                        let s3 = client(s, side);
                        let sent = s3.extend_retention(&key, &at.version, until).await;
                        sent.map_err(|e| format!("{key}: {e}"))
                    };
                    (what, until, r)
                })
                .buffer_unordered(EXTENDS);
            let mut out = Vec::new();
            while let Some(r) = sends.next().await {
                out.push(r);
            }
            out
        };
        for (what, until, r) in results {
            let at = match what {
                What::File(i) => &mut inv.files[i as usize].at,
                What::Copy(i) => &mut inv.copies[i as usize].at,
            };
            match r {
                Ok(()) => {
                    done.extended += 1;
                    at.lock.until = until;
                    at.lock.compliance = true;
                }
                Err(e) => {
                    why = e;
                    failed.push((what, until));
                }
            }
        }
        if failed.is_empty() {
            return;
        }
        if last {
            let n = failed.len();
            done.failures
                .push(format!("{n} locks couldn't be extended, the last {why}"));
        }
        todo = failed;
    }
}

/// Delete all that is due: markers, notes and copies first, then, in batches, the files that no
/// copy still listed names. Before each step the records are listed again, so one that has just
/// arrived protects what it names; anything unclear stops the rest.
pub async fn delete(
    s: &Setup,
    work: &Path,
    inv: &mut Inventory,
    v: &Verdicts,
    clock: &Clock,
    done: &mut Done,
) {
    let Some(plan) = look_again(s, work, inv, v, clock, done).await else {
        return;
    };
    let markers = std::mem::take(&mut inv.markers);
    let all = markers.iter().map(|m| (m.side, m.key.clone(), &*m.version));
    send(s, all.collect(), done).await;

    let notes = plan.due_notes.iter().map(|i| {
        let n = &inv.notes[*i as usize];
        (Side::Nightly, n.key.clone(), &*n.at.version)
    });
    let ok = send(s, notes.collect(), done).await;
    for (i, _) in plan.due_notes.iter().zip(ok).filter(|(_, ok)| *ok) {
        inv.notes[*i as usize].gone = true;
    }
    let unreadable = plan.due_unreadable.iter().map(|i| {
        let u = &inv.unreadable[*i as usize];
        (u.side, u.key.clone(), &*u.at.version)
    });
    let ok = send(s, unreadable.collect(), done).await;
    for (i, _) in plan.due_unreadable.iter().zip(ok).filter(|(_, ok)| *ok) {
        inv.unreadable[*i as usize].gone = true;
    }
    let copies = plan.due_copies.iter().map(|i| {
        let c = &inv.copies[*i as usize];
        (c.side, c.name.record.clone(), &*c.at.version)
    });
    let ok = send(s, copies.collect(), done).await;
    for (i, _) in plan.due_copies.iter().zip(ok).filter(|(_, ok)| *ok) {
        let c = &mut inv.copies[*i as usize];
        c.gone = true;
        done.gone_copies.push(c.name.clone());
    }

    let mut refused = HashSet::new();
    loop {
        let Some(plan) = look_again(s, work, inv, v, clock, done).await else {
            return;
        };
        let due = plan.due_files.iter().filter(|i| !refused.contains(*i));
        let batch: Vec<u32> = due.take(BATCH).copied().collect();
        if batch.is_empty() {
            return;
        }
        let files = batch.iter().map(|i| {
            let f = &inv.files[*i as usize];
            (f.side, names::object(&f.id), &*f.at.version)
        });
        let ok = send(s, files.collect(), done).await;
        for (i, ok) in batch.into_iter().zip(ok) {
            if !ok {
                refused.insert(i);
                continue;
            }
            let f = &mut inv.files[i as usize];
            f.gone = true;
            done.deleted_files += 1;
            if f.side == Side::Nightly {
                done.files.push(f.id);
            }
        }
    }
}

async fn look_again(
    s: &Setup,
    work: &Path,
    inv: &mut Inventory,
    v: &Verdicts,
    clock: &Clock,
    done: &mut Done,
) -> Option<Plan> {
    scan::refresh(s, work, inv).await;
    done.blocked = rules::blocks(inv, v, clock.now());
    let clear = done.blocked.is_empty();
    clear.then(|| rules::plan(inv, v, clock.start()))
}

/// Delete each exact version; whether each went, in order. A refusal is not tried again: it is
/// the provider's lock doing its work, and what it names is worked out anew tomorrow.
async fn send(s: &Setup, all: Vec<(Side, String, &str)>, done: &mut Done) -> Vec<bool> {
    let results: Vec<Option<String>> = futures_util::stream::iter(all)
        .map(|(side, key, version)| async move {
            let sent = client(s, side).delete_version(&key, version).await;
            sent.err().map(|e| format!("{key}: {e}"))
        })
        .buffered(DELETES)
        .collect()
        .await;
    let failed = results.iter().flatten().count();
    if let Some(last) = results.iter().flatten().last() {
        done.failures
            .push(format!("{failed} deletions were refused, the last {last}"));
    }
    results.into_iter().map(|r| r.is_none()).collect()
}

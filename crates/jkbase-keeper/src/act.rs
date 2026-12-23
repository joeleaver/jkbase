//! Carrying a plan out: extending locks, deleting exact versions. Every step is worked out anew
//! from the buckets each run, and each request can be repeated, so a crash anywhere costs
//! nothing but the rest of the run (what it leaves untold: [`crate::tell`]).

use crate::clock::Clock;
use crate::config::Setup;
use crate::rules::{self, MAX_AHEAD, Plan, Verdicts};
use crate::scan::{self, client};
use crate::tell::{Intent, Names, What, locate};
use crate::view::{Inventory, Side};
use futures_util::StreamExt;
use jkbase_backup::names;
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
    pub gone: Names,
    /// Those whose deletion ended in an error.
    pub unsure: Names,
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

/// Delete what is due and was told ([`Intent`]): markers, notes and copies first, then, in
/// batches, the files that no copy still listed names. Before each step the records are listed
/// again, so one that has just arrived protects what it names; anything unclear stops the rest.
pub async fn delete(
    s: &Setup,
    work: &Path,
    inv: &mut Inventory,
    v: &Verdicts,
    mut intent: Intent,
    clock: &Clock,
    done: &mut Done,
) {
    let Some(plan) = look_again(s, work, inv, v, clock, done).await else {
        return;
    };
    let markers = (0..inv.markers.len()).map(|i| What::Marker(i as u32));
    let notes = plan.due_notes.into_iter().map(What::Note);
    let unreadable = plan.due_unreadable.into_iter().map(What::Unreadable);
    let copies = plan.due_copies.into_iter().map(What::Copy);
    let heads = markers.chain(notes).chain(unreadable).chain(copies);
    let heads = intent.take(heads, usize::MAX);
    send(s, inv, heads, done).await;
    loop {
        let Some(plan) = look_again(s, work, inv, v, clock, done).await else {
            return;
        };
        let files = plan.due_files.into_iter().map(What::File);
        let batch = intent.take(files, BATCH);
        if batch.is_empty() {
            return;
        }
        send(s, inv, batch, done).await;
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

/// Delete each exact version, and note what became of it. A refusal is not tried again: it is
/// the provider's lock doing its work, and what is due is worked out anew tomorrow. But an
/// error can also be an answer lost on its way, so what it was about may have gone.
async fn send(s: &Setup, inv: &mut Inventory, all: Vec<What>, done: &mut Done) {
    let view = &*inv;
    let results: Vec<(What, Option<String>)> = futures_util::stream::iter(all)
        .map(|w| async move {
            let (side, key, version) = locate(view, w);
            let sent = client(s, side).delete_version(&key, version).await;
            (w, sent.err().map(|e| format!("{key}: {e}")))
        })
        .buffered(DELETES)
        .collect()
        .await;
    let (mut failed, mut last) = (0, String::new());
    for (w, error) in results {
        if let Some(e) = error {
            (failed, last) = (failed + 1, e);
            done.unsure.add(inv, w);
            continue;
        }
        done.gone.add(inv, w);
        match w {
            // Not looked at again.
            What::Marker(_) => {}
            What::Note(i) => inv.notes[i as usize].gone = true,
            What::Unreadable(i) => inv.unreadable[i as usize].gone = true,
            What::Copy(i) => inv.copies[i as usize].gone = true,
            What::File(i) => {
                inv.files[i as usize].gone = true;
                done.deleted_files += 1;
            }
        }
    }
    if failed > 0 {
        done.failures
            .push(format!("{failed} deletions were refused, the last {last}"));
    }
}

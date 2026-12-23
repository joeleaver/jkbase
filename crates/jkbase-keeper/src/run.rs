//! One day's run: list, extend, delete, check, report, note.
//!
//! Locks are extended first, as that is what can't wait. Deletion uses the verdicts of earlier
//! runs only, and starts only once a report of it is known to be writable: what goes must be
//! told. The report is written before the notes that count its email as sent, so a crash
//! between them sends it twice rather than never.

use crate::act::{self, Done};
use crate::checker::Checker;
use crate::clock::Clock;
use crate::config::{RunLock, Setup};
use crate::notes::{self, Notes, Store};
use crate::rules::{self, Plan};
use crate::view::{CLOCK_SLACK, Inventory, Side, plain};
use crate::{alerts, checks, due, growth, outbox, scan};
use anyhow::{Context, Result, ensure};
use jkbase_backup::report::{
    Alert, CopyName, Deletion, Email, FileIds, KeeperReport, Subject, Verdict,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// What a run came to.
#[derive(Debug)]
pub struct Outcome {
    pub report: KeeperReport,
    pub extended: u64,
    pub deleted_files: u64,
    /// What an operator must look at; any at all, and the program ends with an error.
    pub problems: Vec<String>,
}

/// Run once, `now` being this machine's clock. Without a `checker` nothing is checked, so
/// nothing new is ever called good, and a person is told; locks are still extended.
pub async fn run(s: &Setup, checker: Option<&dyn Checker>, now: u64) -> Result<Outcome> {
    run_by(s, checker, &Clock::from(now)).await
}

pub(crate) async fn run_by(
    s: &Setup,
    checker: Option<&dyn Checker>,
    timer: &Clock,
) -> Result<Outcome> {
    let now = timer.start();
    let _lock = RunLock::take(&s.state_dir)?;
    let mut problems = Vec::new();
    // Without scratch no part list can be read and no copy checked, but locks can't wait.
    let (scratch, no_scratch) = match work_dir(&s.state_dir) {
        Ok(dir) => (Some(dir), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    let work = scratch.as_ref().map_or(s.state_dir.as_path(), |d| d.path());
    let store = Store::new(&s.state_dir);
    let (mut notes, lost) = store.load(true)?;
    if let Some(why) = &lost {
        problems.push(format!(
            "the keeper's notes are lost ({why}): nothing is deleted until every item is checked again"
        ));
    }
    let clock = clock_fault(s, &notes, now).await;
    let mut inv = scan::scan(s, work).await;
    inv.gaps.extend(no_scratch);
    let mut done = Done::default();
    if s.hourly.is_none() {
        tracing::warn!("no [hourly] in the config: if there is such a bucket, nobody clears it");
    }
    if clock.is_none() {
        notes::follow_unread(&mut notes, &inv, now);
        let plan = rules::plan(&inv, &notes.verdicts(), now);
        act::extend(s, &mut inv, &plan, now, &mut done).await;
    }

    done.blocked = blocks(&inv, &notes, clock.as_ref(), timer);
    if s.deletion && done.blocked.is_empty() {
        match rehearse(s, &inv, &notes, now) {
            Ok(()) => act::delete(s, work, &mut inv, &notes.verdicts(), timer, &mut done).await,
            Err(e) => {
                let why = format!("a report of what goes couldn't be written: {e:#}");
                done.blocked.push(why);
            }
        }
    }
    problems.append(&mut done.failures);

    match checker {
        None => problems.push(
            "this keeper was built without a checker: no copy is checked, so none is called good"
                .into(),
        ),
        // Without the whole listing a file could look missing that isn't.
        Some(_) if clock.is_some() || !inv.nightly_listed || scratch.is_none() => {}
        Some(c) => {
            let ran = checks::run(s, work, &inv, &mut notes, &store, c, now).await;
            ran.context("checking")?;
        }
    }

    let plan = rules::plan(&inv, &notes.verdicts(), now);
    let whole = clock.is_none() && inv.gaps.is_empty() && inv.nightly_listed;
    let mut email = None;
    let mut baseline = None;
    let mut alerts = Vec::new();
    if whole {
        notes::follow(&mut notes, &listed(&inv), &subjects(&plan), now);
        let opened = inv.unreadable.iter().all(|u| u.discarded);
        if notes.rebuilding && opened && due::all_checked(&inv, &plan, &notes) {
            notes.rebuilding = false;
        }
        if !notes.rebuilding {
            let is = growth::current(&inv, &plan);
            let was = store.load_baseline();
            if let Some(found) = growth::count(was.as_ref(), &is, &mut notes.growth, now) {
                email = found;
                baseline = Some(is);
            }
        }
        alerts = alerts::about_copies(&inv, &plan, &notes, now);
    }
    problems.extend(
        done.blocked
            .iter()
            .map(|b| format!("nothing was deleted: {b}")),
    );
    problems.extend(alerts::unsure(&inv, &plan, &notes, now));
    problems.extend(rules::unread(&inv, &notes.verdicts(), now).given_up);
    problems.extend(odd_locks(&inv, now));
    if !inv.strangers.is_empty() {
        problems.push(format!(
            "{} names no program of ours writes, left alone; the first is {}",
            inv.strangers.len(),
            inv.strangers[0]
        ));
    }
    for p in problems.iter_mut().chain(&mut done.blocked) {
        *p = plain(p);
    }
    let said = problems
        .iter()
        .map(|p| Alert::Keeper { message: p.clone() });
    alerts.extend(said);

    notes.seq = outbox::next_seq(&s.report_dir, notes.seq, now)?;
    notes.last_run = notes.last_run.max(now);
    let report = report(s, &inv, &notes, done, alerts, email, now);
    outbox::put(&s.report_dir, &s.signing, &report.0)?;
    store.save(&notes)?;
    if let Some(b) = baseline {
        store.save_baseline(&b)?;
    }
    let (report, extended, deleted_files) = report;
    Ok(Outcome {
        report,
        extended,
        deleted_files,
        problems,
    })
}

/// What a run would extend and delete now, as lines to print. Changes nothing, here or there.
pub async fn dry_run(s: &Setup, now: u64) -> Result<Vec<String>> {
    let _lock = RunLock::take(&s.state_dir)?;
    let work = work_dir(&s.state_dir)?;
    let (notes, _) = Store::new(&s.state_dir).load(false)?;
    let timer = Clock::from(now);
    let clock = clock_fault(s, &notes, now).await;
    let mut inv = scan::scan(s, work.path()).await;
    let verdicts = notes.verdicts();
    let plan = rules::plan(&inv, &verdicts, now);
    let mut out: Vec<String> = Vec::new();
    for b in blocks(&inv, &notes, clock.as_ref(), &timer) {
        out.push(format!("deletion is blocked: {b}"));
    }
    if !s.deletion {
        out.push("deletion is off in the config".into());
    }
    let copy = |i: &u32| {
        let n = &inv.copies[*i as usize].name;
        crate::view::at(&n.record, &n.version_id)
    };
    for (i, until) in &plan.extend_copies {
        out.push(format!("extend {} to {until}", copy(i)));
    }
    for (i, until) in &plan.extend_files {
        out.push(format!("extend {} to {until}", file(&inv, *i)));
    }
    for m in &inv.markers {
        out.push(format!(
            "delete marker {}",
            crate::view::at(&m.key, &m.version)
        ));
    }
    for i in &plan.due_notes {
        let n = &inv.notes[*i as usize];
        out.push(format!("delete {}", crate::view::at(&n.key, &n.at.version)));
    }
    for i in &plan.due_unreadable {
        let u = &inv.unreadable[*i as usize];
        out.push(format!("delete {}", crate::view::at(&u.key, &u.at.version)));
    }
    out.extend(
        plan.due_copies
            .iter()
            .map(|i| format!("delete {}", copy(i))),
    );
    // The files that go once those copies have gone.
    for i in &plan.due_copies {
        inv.copies[*i as usize].gone = true;
    }
    let after = rules::plan(&inv, &verdicts, now);
    let files = after.due_files.iter();
    out.extend(files.map(|i| format!("delete {}", file(&inv, *i))));
    Ok(out)
}

fn file(inv: &Inventory, i: u32) -> String {
    let f = &inv.files[i as usize];
    crate::view::at(&jkbase_backup::names::object(&f.id), &f.at.version)
}

/// Scratch for one run, emptied of what a killed run left: it may hold tenants' plaintext.
fn work_dir(state: &Path) -> Result<tempfile::TempDir> {
    let dir = state.join("work");
    if let Err(e) = std::fs::remove_dir_all(&dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e).context("clearing the scratch directory");
    }
    std::fs::create_dir(&dir).context("making the scratch directory")?;
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(&dir, mode)?;
    tempfile::TempDir::new_in(&dir).context("making the scratch directory")
}

/// Why the clock can't be relied on, if so. A lock set by a wrong clock can't be undone and a
/// deletion can't either, so this machine and the provider must agree, and time must not have
/// gone back since the last run.
async fn clock_fault(s: &Setup, notes: &Notes, now: u64) -> Option<String> {
    if notes.last_run > now + CLOCK_SLACK {
        return Some(format!(
            "the clock says {now}, before the last run at {}",
            notes.last_run
        ));
    }
    match s.nightly.provider_time().await {
        Ok(t) if t.abs_diff(now) <= CLOCK_SLACK => None,
        Ok(t) => Some(format!("the clock says {now}, and the provider's {t}")),
        Err(e) => Some(format!("the provider's clock couldn't be read: {e}")),
    }
}

/// Every reason to delete nothing, but the switch.
fn blocks(inv: &Inventory, notes: &Notes, fault: Option<&String>, clock: &Clock) -> Vec<String> {
    let mut why = rules::blocks(inv, &notes.verdicts(), clock.now());
    if let Some(c) = fault {
        why.push(format!("{c}; no lock was extended either"));
    }
    if notes.rebuilding {
        let unsure = alerts::unsure(
            inv,
            &rules::plan(inv, &notes.verdicts(), clock.now()),
            notes,
            clock.now(),
        );
        let hint = match unsure.is_empty() {
            true => "",
            false => {
                ": checks that come to nothing hold it up, each named in the report; mend what stops \
                 them, or give those copies up in discard_records"
            }
        };
        why.push(format!(
            "not every item has been checked since the notes began{hint}"
        ));
    }
    let vanished = notes::vanished(notes, &listed(inv), clock.start());
    if vanished > 0 {
        why.push(format!(
            "{vanished} copies are gone whose locks still run, which nobody can have deleted"
        ));
    }
    why
}

/// Sign a report in which all that is due has gone, and write as much to where reports go: if
/// either can't be done, nothing may be deleted.
fn rehearse(s: &Setup, inv: &Inventory, notes: &Notes, now: u64) -> Result<()> {
    let plan = rules::plan(inv, &notes.verdicts(), now);
    let due = plan.due_copies.iter();
    let done = Done {
        gone_copies: due.map(|i| inv.copies[*i as usize].name.clone()).collect(),
        ..Done::default()
    };
    let (report, ..) = report(s, inv, notes, done, vec![], None, now);
    outbox::rehearse(&s.report_dir, &s.signing, &report)
}

fn listed(inv: &Inventory) -> HashMap<CopyName, u64> {
    let nightly = inv.copies.iter();
    let nightly = nightly.filter(|c| c.side == Side::Nightly && !c.gone);
    nightly.map(|c| (c.name.clone(), c.at.lock.until)).collect()
}

fn subjects(plan: &Plan) -> Vec<Subject> {
    plan.items.keys().copied().collect()
}

/// Locks further ahead than this program ever sets one: someone else holds a key that can.
fn odd_locks(inv: &Inventory, now: u64) -> Option<String> {
    let far = now + rules::MAX_AHEAD + crate::view::DAY;
    let files = inv.files.iter().map(|f| f.at.lock.until);
    let copies = inv.copies.iter().map(|c| c.at.lock.until);
    let notes = inv.notes.iter().map(|n| n.at.lock.until);
    let all = files.chain(copies).chain(notes);
    let n = all.filter(|t| *t > far).count();
    (n > 0).then(|| format!("{n} locks run more than 31 days ahead, which the keeper never sets"))
}

fn report(
    s: &Setup,
    inv: &Inventory,
    notes: &Notes,
    done: Done,
    alerts: Vec<Alert>,
    large_deletion: Option<Email>,
    now: u64,
) -> (KeeperReport, u64, u64) {
    let there = |side| inv.files.iter().filter(move |f| f.side == side && !f.gone);
    let left: HashSet<_> = there(Side::Nightly).map(|f| f.id).collect();
    let copies = inv.copies.iter();
    let mut verdicts: Vec<Verdict> = copies
        .filter(|c| c.side == Side::Nightly && !c.gone)
        .filter_map(|c| {
            let checked = notes.copies.get(&c.name)?.checked.as_ref()?;
            Some(Verdict {
                copy: c.name.clone(),
                good: checked.good,
                checked_unix: checked.unix,
                why: checked.why.clone(),
            })
        })
        .collect();
    verdicts.sort_by(|a, b| a.copy.cmp(&b.copy));
    let report = KeeperReport {
        format: KeeperReport::FORMAT,
        seq: notes.seq,
        bucket: s.nightly.bucket().into(),
        run_unix: now,
        deletion: match (s.deletion, done.blocked.is_empty()) {
            (false, _) => Deletion::Off,
            (true, true) => Deletion::On,
            (true, false) => Deletion::Blocked(done.blocked),
        },
        verdicts,
        gone: FileIds::new(done.files.into_iter().filter(|id| !left.contains(id))),
        gone_copies: done.gone_copies,
        listed: inv.nightly_listed.then(|| FileIds::new(left)),
        alerts,
        large_deletion,
    };
    (report, done.extended, done.deleted_files)
}

/// The keeper reads tenants' data and holds the only key that deletes: never as root.
pub fn refuse_root(euid: u32) -> Result<()> {
    ensure!(
        euid != 0,
        "the keeper runs as its own system user, never as root (docs/keeper.md)"
    );
    Ok(())
}

//! One day's run: list, extend, check, tell, delete, report.
//!
//! Locks are extended first, as that is what can't wait. Deletion comes last, and only of what
//! a report on disk already names ([`crate::tell`]): so from the first deletion on, nothing that
//! fails can leave one untold. It uses no verdict a person hasn't had since the run before.

use crate::act::{self, Done};
use crate::checker::Checker;
use crate::clock::Clock;
use crate::config::{RunLock, Setup};
use crate::notes::{self, Notes, Store};
use crate::rules::{self, Plan};
use crate::steps::step;
use crate::tell::{self, Intent, Said};
use crate::view::{CLOCK_SLACK, Inventory, Side, at, plain};
use crate::{alerts, checks, due, growth, line, losses, outbox, reread, scan};
use anyhow::{Context, Result, ensure};
use jkbase_backup::report::{CopyName, Deletion, KeeperReport, Subject, Versions};
use std::collections::{BTreeMap, HashMap};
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
    let last_report = outbox::last(&s.report_dir, &s.signing).unwrap_or_else(|e| {
        problems.push(format!(
            "the last report can't be read ({e:#}): if that run was cut off, what it deleted is \
             only told there"
        ));
        None
    });
    if let Some(r) = &last_report {
        losses::recall(&mut notes, r);
    }
    let before = last_report.map_or_else(Versions::default, |r| r.deleting);
    let clock = clock_fault(s, &notes, now).await;
    let mut inv = scan::scan(s, work).await;
    inv.gaps.extend(no_scratch);
    mark_uncheckable(&mut inv, checker);
    let sure_now = clock.is_none().then_some(now);
    let (earlier, unsettled) = tell::settle(before, &inv, sure_now);
    if !earlier.is_empty() {
        let [copies, files, others] = earlier.count();
        problems.push(format!(
            "an earlier run was cut off, or got no clear answer: of what it had said it would \
             delete, {copies} copies, {files} files and {others} other versions have gone"
        ));
    }
    if s.hourly.is_none() {
        tracing::warn!("no [hourly] in the config: if there is such a bucket, nobody clears it");
    }
    let mut done = Done::default();
    // Before anything tells of a loss: see [`crate::reread`].
    match reread::find(&store, &inv, sure_now) {
        Ok((found, removed)) => {
            inv.reread = found;
            problems.extend(removed.map(|e| {
                format!(
                    "the log of parts read back couldn't be read or changed ({e}), and was removed: \
                     every part is read again"
                )
            }));
        }
        Err(e) => problems.push(format!(
            "the log of parts read back can't be read or changed ({e:#}): files that were lost may \
             be taken as read if they come back. Remove the file `parts` from the state directory"
        )),
    }
    if inv.nightly_listed {
        // Not saved here: if this run gets no further than its report, the next takes it from there.
        losses::note(&mut notes, &inv, sure_now);
    }
    losses::distrust(&mut notes, &inv, sure_now);
    if clock.is_none() {
        notes::follow_unread(&mut notes, &inv, now);
        let plan = rules::plan(&inv, &notes.verdicts(), now);
        act::extend(s, &mut inv, &plan, now, &mut done).await;
    }

    // What is deleted below goes by what was known up to here.
    let (known, rebuilding) = (notes.verdicts(), notes.rebuilding);
    let mut heard = Vec::new();
    match checker {
        None => problems.push(
            "this keeper was built without a checker: no copy is checked, so none is called good"
                .into(),
        ),
        // Without the whole listing a file could look missing that isn't.
        Some(_) if clock.is_some() || !inv.nightly_listed || scratch.is_none() => {}
        Some(c) => heard = checks::run(s, work, &inv, &mut notes, &store, c, now).await,
    }

    let verdicts = notes.verdicts();
    let plan = rules::plan(&inv, &verdicts, now);
    let mut said = Said::default();
    let (mut counted, mut uncounted) = (None, None);
    let mut last = Vec::new();
    if clock.is_none() && inv.whole() {
        notes::follow(&mut notes, &listed(&inv), &subjects(&plan), now);
        line::follow(&mut notes, &inv, &plan.items);
        let opened = inv.unreadable.iter().all(|u| u.discarded);
        if notes.rebuilding && opened && due::all_checked(&inv, &plan, &notes) {
            notes.rebuilding = false;
        }
        if !notes.rebuilding {
            match store.load_baseline() {
                Ok(was) => {
                    if was.is_none() && notes.growth.counted.is_some() {
                        problems.push(
                            "the last count of what is kept is lost: if much was retired since, \
                             this is all that is said of it"
                                .into(),
                        );
                    }
                    let is = growth::current(&inv, &plan);
                    let mut growth = notes.growth.clone();
                    let found = growth::count(was.as_ref(), &is, &mut growth, &notes.since, now);
                    if let Some(email) = found {
                        said.email = email;
                        counted = Some((growth, is));
                    }
                }
                Err(e) => uncounted = Some(format!("the last count of what is kept: {e:#}")),
            }
        }
    }
    let told = losses::as_listed(&notes, &inv);
    let shown = rules::plan(&inv, &told.verdicts(), now);
    if clock.is_none() && inv.whole() {
        let more;
        (said.alerts, more) = alerts::about_copies(&inv, &shown, &told, now);
        last.extend(more);
    }
    let mut blocked = blocks(&inv, &plan, &notes, clock.as_ref(), timer);
    blocked.extend(uncounted);
    if rebuilding && !notes.rebuilding {
        blocked.push("every item has been checked again only now".into());
    }
    if !unsettled.is_empty() {
        blocked.push("what an earlier run deleted isn't known yet".into());
    }
    let mut intent = Intent::default();
    if s.deletion && blocked.is_empty() {
        intent = Intent::of(&mut inv, &known, &verdicts, now);
        if intent.cut {
            last.push("more is due than one run may delete: the rest goes in later runs".into());
        }
    }
    last.extend(alerts::unsure(&inv, &plan, &notes, now));
    last.extend(alerts::overdue(&plan, &notes, now));
    last.extend(rules::unread(&inv, &verdicts, now).given_up);
    last.extend(odd_locks(&inv, now));
    last.extend(strangers(&inv, &s.expected, now));
    last.append(&mut heard);

    // From here on the order is what matters. Nothing goes, and no email counts as sent, before
    // the report that says so is on disk.
    let first = outbox::next_seq(&s.report_dir, notes.seq, now)?;
    notes.seq = first + 1;
    // A time nobody confirmed would make every later run look like one in the past.
    if clock.is_none() {
        notes.last_run = notes.last_run.max(now);
    }
    if let Err(e) = outbox::prune(&s.report_dir) {
        last.push(format!("old reports couldn't be cleared away: {e:#}"));
    }
    let write = |inv: &Inventory, done: &Done, blocked: &[String], names, seq| {
        let (gone, deleting) = names;
        let nothing = blocked.iter().map(|b| match done.gone.is_empty() {
            true => format!("nothing was deleted: {b}"),
            false => format!("deletion stopped: {b}"),
        });
        let problems = problems.iter().chain(&done.failures).cloned();
        let said = Said {
            deletion: Some(match (s.deletion, blocked.is_empty()) {
                (false, _) => Deletion::Off,
                (true, true) => Deletion::On,
                (true, false) => Deletion::Blocked(blocked.to_vec()),
            }),
            problems: problems
                .chain(nothing)
                .chain(last.iter().cloned())
                .collect(),
            ..said.clone()
        };
        let there = (inv, &shown, &told);
        let (report, all) = tell::report(s, there, said, gone, deleting, (seq, now));
        outbox::put(&s.report_dir, &s.signing, &report)?;
        anyhow::Ok((report, all))
    };
    let mut down = None;
    let mut kept = false;
    let announce = !intent.is_empty() || said.email.is_some();
    if announce {
        let deleting = match intent.is_empty() {
            true => unsettled.clone(),
            false => intent.versions(),
        };
        let names = (earlier.clone(), deleting);
        match write(&inv, &done, &blocked, names, first) {
            Ok(r) => down = Some(r),
            Err(e) => blocked.push(format!("a report of what goes couldn't be written: {e:#}")),
        }
    }
    if down.is_some() || !announce {
        match keep(&store, &mut notes, &mut counted) {
            Ok(()) => kept = true,
            Err(e) => blocked.push(format!("the keeper's notes couldn't be saved: {e:#}")),
        }
    }
    let delete = !intent.is_empty() && blocked.is_empty();
    if delete {
        act::delete(s, work, &mut inv, &verdicts, intent, timer, &mut done).await;
        blocked = done.blocked.clone();
    }
    let (report, all) = match down {
        Some(r) if kept && !delete => r,
        _ => {
            let deleting = match unsettled.is_empty() {
                true => done.unsure.clone().versions(),
                false => unsettled,
            };
            let names = (earlier.join(done.gone.clone()), deleting);
            let mut r = write(&inv, &done, &blocked, names, first + 1)?;
            // It may be there also if writing it ended in an error.
            if announce && let Err(e) = outbox::replaced(&s.report_dir, first) {
                tracing::warn!("the report before deletion stays: {e:#}");
            }
            if !kept && let Err(e) = keep(&store, &mut notes, &mut counted) {
                r.1.push(format!("the keeper's notes couldn't be saved: {e:#}"));
            }
            r
        }
    };
    Ok(Outcome {
        report,
        extended: done.extended,
        deleted_files: done.deleted_files,
        problems: all.iter().map(|p| plain(p)).collect(),
    })
}

/// Save the notes, with the day's count if there is one: what it found has been told.
fn keep(
    store: &Store,
    notes: &mut Notes,
    counted: &mut Option<(growth::Growth, growth::Baseline)>,
) -> Result<()> {
    if let Some((growth, _)) = counted {
        notes.growth = growth.clone();
    }
    store.save(notes)?;
    if let Some((_, baseline)) = counted {
        store.save_baseline(baseline)?;
    }
    Ok(())
}

/// What a run would extend and delete now, as lines to print. Changes nothing, here or there.
/// The `checker` is only asked what kinds it knows.
pub async fn dry_run(s: &Setup, checker: Option<&dyn Checker>, now: u64) -> Result<Vec<String>> {
    let _lock = RunLock::take(&s.state_dir)?;
    let work = work_dir(&s.state_dir)?;
    let (notes, _) = Store::new(&s.state_dir).load(false)?;
    let timer = Clock::from(now);
    let clock = clock_fault(s, &notes, now).await;
    let mut inv = scan::scan(s, work.path()).await;
    mark_uncheckable(&mut inv, checker);
    let verdicts = notes.verdicts();
    let plan = rules::plan(&inv, &verdicts, now);
    let mut out: Vec<String> = Vec::new();
    for b in blocks(&inv, &plan, &notes, clock.as_ref(), &timer) {
        out.push(format!("deletion is blocked: {b}"));
    }
    if !s.deletion {
        out.push("deletion is off in the config".into());
    }
    let copy = |i: &u32| {
        let n = &inv.copies[*i as usize].name;
        crate::view::at(&n.record, &n.version_id)
    };
    for i in plan.items.values().flat_map(|item| &item.held) {
        out.push(format!(
            "keep {}: it has no verdict, and no copy of its item is known to be good",
            copy(i)
        ));
    }
    for (i, until) in &plan.extend_copies {
        out.push(format!("extend {} to {until}", copy(i)));
    }
    for (i, until) in &plan.extend_files {
        out.push(format!("extend {} to {until}", file(&inv, *i)));
    }
    let intent = Intent::of(&mut inv, &verdicts, &verdicts, now);
    out.extend(intent.all().into_iter().map(|w| {
        let marker = if matches!(w, tell::What::Marker(_)) {
            "marker "
        } else {
            ""
        };
        let (_, key, version) = tell::locate(&inv, w);
        format!("delete {marker}{}", crate::view::at(&key, version))
    }));
    Ok(out)
}

fn file(inv: &Inventory, i: u32) -> String {
    let f = &inv.files[i as usize];
    crate::view::at(&jkbase_backup::names::object(&f.id), &f.at.version)
}

/// Scratch for one run, emptied of what a killed run left: it may hold tenants' plaintext.
fn work_dir(state: &Path) -> Result<tempfile::TempDir> {
    step("make the scratch directory")?;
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

fn mark_uncheckable(inv: &mut Inventory, checker: Option<&dyn Checker>) {
    let Some(checker) = checker else { return };
    for c in &mut inv.copies {
        c.uncheckable = !checker.knows(c.kind);
    }
}

/// Every reason to delete nothing, but the switch.
fn blocks(
    inv: &Inventory,
    plan: &Plan,
    notes: &Notes,
    fault: Option<&String>,
    clock: &Clock,
) -> Vec<String> {
    let mut why = rules::blocks(inv, &notes.verdicts(), clock.now());
    if let Some(c) = fault {
        why.push(format!("{c}; no lock was extended either"));
    }
    if notes.rebuilding {
        let kinds = plan.items.values().any(|item| {
            let mut copies = item.copies.iter().map(|i| &inv.copies[*i as usize]);
            !due::settled(inv, item, notes) && copies.any(|c| c.uncheckable && !c.discarded)
        });
        let hint = match kinds {
            true => {
                ": copies of a kind this keeper can't check hold it up; update the keeper, or give \
                 them up in discard_records"
            }
            false => "",
        };
        why.push(format!(
            "not every item has been checked since the notes began{hint}"
        ));
    }
    let mut there = listed(inv);
    // Listed, if not served: a gap, and no loss.
    there.extend(inv.unfetched.iter().map(|c| (c.clone(), 0)));
    let vanished = notes::vanished(notes, &there, clock.start());
    if vanished > 0 {
        why.push(format!(
            "{vanished} copies are gone whose locks still run, which nobody can have deleted"
        ));
    }
    why
}

fn listed(inv: &Inventory) -> HashMap<CopyName, u64> {
    let nightly = inv.copies.iter();
    let nightly = nightly.filter(|c| c.side == Side::Nightly && !c.gone);
    nightly.map(|c| (c.name.clone(), c.at.lock.until)).collect()
}

fn subjects(plan: &Plan) -> Vec<Subject> {
    plan.items.keys().copied().collect()
}

/// The problem line for the objects of no program of ours. Those still expected are only
/// logged, or one known object would fail every run while its lock holds it there.
fn strangers(inv: &Inventory, expected: &BTreeMap<String, u64>, now: u64) -> Option<String> {
    let still = |name: &String| expected.get(name).filter(|until| now < **until);
    let (known, unknown): (Vec<_>, Vec<_>) =
        inv.strangers.iter().partition(|(n, _)| still(n).is_some());
    if !known.is_empty() {
        let names: BTreeMap<_, _> = known
            .iter()
            .filter_map(|(n, _)| Some((n, still(n)?)))
            .collect();
        let until = names.iter().map(|(n, t)| {
            let day = jkbase_s3::time::to_iso8601(**t).unwrap_or_default();
            format!("{n:?} until {}", day.get(..10).unwrap_or_default())
        });
        tracing::info!(
            "{} versions of expected names, left alone: {}",
            known.len(),
            until.collect::<Vec<_>>().join(", ")
        );
    }
    let (name, version) = unknown.first()?;
    Some(format!(
        "{} names no program of ours writes, left alone; the first is {}",
        unknown.len(),
        at(name, version)
    ))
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

/// The keeper reads tenants' data and holds the only key that deletes: never as root.
pub fn refuse_root(euid: u32) -> Result<()> {
    ensure!(
        euid != 0,
        "the keeper runs as its own system user, never as root (docs/keeper.md)"
    );
    Ok(())
}

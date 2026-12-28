//! Watching over the backups: takes in the keeper's reports, records its verdicts, and says what a
//! person must hear (docs/cold-storage-tier-design.md, "What the keeper trusts"; docs/keeper.md,
//! "What the server does with a report").
//!
//! - **On a thread of its own**, so an upload that hangs doesn't silence it. If it hangs itself,
//!   the board it writes says so ([`BackupBoard`]); a look that panics is an alert, and the next
//!   one starts as usual.
//! - **A report counts once, in order** (P0-RPT-2): its number must be above the last taken, which
//!   is kept in the control store. What is older, repeated or not the keeper's changes nothing.
//! - **A verdict is only as good as its copy** (P0-RPT-3): it names a record and version, and the
//!   catalogue says whose copy that is and which index sequence it held
//!   ([`Store::record_copy_verdicts`]). The slow tier frees local files by it.
//! - **What it says first, then the number**: cut off between them, the report is read again, and
//!   changes nothing it had changed already.
//! - **A run that deletes makes two reports**, one of what it is about to delete and one of what
//!   became of it, which takes the first one's place. We may see either or both, or only the first
//!   if the run was cut off. Its email is told once; what may have gone counts as not there from the
//!   first on, and as gone once a report says so ([`Store::record_copies_there`]).
//! - **An unfinished deletion may be carried on for days**, and its email may come with every run:
//!   it is still told once.
//! - **How a person hears**: the lines go to the board, where a check outside the server reads
//!   them and sends an email, and to the log, each about once a day. The server itself sends none.

mod control_copies;
mod intake;
mod items;
mod lines;

use super::{FilesSource, TICK, now_unix, priority};
use anyhow::{Context, Result};
use futures_util::FutureExt;
use intake::{Outbox, Seen};
use jkbase_backup::ItemId;
use jkbase_backup::names;
use jkbase_backup::report::{
    Alert, Deletion, Email, FileIds, Held, KeeperReport, ReportVerifier, Verdict,
};
use jkbase_common::backup::printable;
use jkbase_common::backup_status::{BackupStatus, LargeDeletion, ReportSeen, Stored, Went};
use jkbase_control::api::BackupBoard;
use jkbase_control::store::{
    CopyVerdict, KeeperState, Store, TakenReport, VerdictOutcome, is_to_come,
};
use lines::Line;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

/// No valid report for this long is an alert.
const SILENT_AFTER_SECS: u64 = 3 * 24 * 60 * 60;
/// How long a large deletion is told of: the outside check looks once a day, and may miss one.
const EMAIL_TOLD_SECS: u64 = 3 * 24 * 60 * 60;
/// A run says what became of its deletions as it ends, and the next if it was cut off: the day until
/// then, and the time it may take, over.
const UNSETTLED_AFTER_SECS: u64 = 36 * 60 * 60;
/// Times the outbox is listed again in one look, for files that went meanwhile.
const LISTINGS: usize = 4;
const SAY_AGAIN_SECS: u64 = 24 * 60 * 60;
/// Verdicts recorded in one transaction.
const VERDICTS_AT_ONCE: usize = 500;
/// Of a report's alerts, how many are remembered: the keeper's own, and those about one thing.
const MOST_OWN: usize = 100;
const MOST_ABOUT_THINGS: usize = 2_000;
/// The longest message remembered: this row is written with every report. (An email's length is
/// bounded by [`KeeperReport::verify`].)
const MESSAGE_BYTES: usize = 1_000;
/// Problems listed in the status.
const MOST_PROBLEMS: usize = 500;
/// Bad copies logged from one report.
const MOST_BAD_LOGGED: usize = 50;
/// Long enough for boot to hand over the object stores.
const FIRST_LOOK: Duration = Duration::from_secs(60);

/// Items not in our catalogue that the config says are known of, each with when its newest copy
/// arrived.
pub(crate) type SetAside = BTreeSet<(ItemId, u64)>;

/// What the config says of the keeper's reports, checked.
#[derive(Default)]
pub(crate) struct ReportsSetup {
    /// `None`: no reports are taken in.
    pub(crate) key: Option<ReportVerifier>,
    pub(crate) dir: PathBuf,
    /// The nightly bucket: a report about another isn't about our copies.
    pub(crate) bucket: String,
    pub(crate) watch_token_sha256: Option<[u8; 32]>,
    pub(crate) set_aside: SetAside,
}

pub(super) struct Watch {
    store: Store,
    files: FilesSource,
    key: Option<ReportVerifier>,
    /// A check outside the server asks for the alerts.
    asked: bool,
    bucket: String,
    outbox: Outbox,
    set_aside: SetAside,
    /// Data disks are copied (`offer_disk_backups`): if not, no copy of one is late.
    disks: bool,
    board: Arc<BackupBoard>,
    /// When each line was last logged.
    said: HashMap<String, u64>,
}

/// Watch on a thread of its own, for as long as the server runs.
pub(super) fn start(mut watch: Watch) -> Result<()> {
    if watch.key.is_none() {
        warn!(
            "off-host backups: no keeper_report_key in the backup config, so the keeper's reports are \
             not read: no copy is ever called good, and nobody is told if the keeper stops"
        );
    }
    let run = move || {
        if let Err(e) = priority::lower_this_thread() {
            warn!(error = %e, "couldn't lower the backup watch's priority");
        }
        let board = watch.board.clone();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(2)
            .build();
        match rt {
            Ok(rt) => rt.block_on(async move {
                tokio::time::sleep(FIRST_LOOK).await;
                loop {
                    guarded(&board, watch.look(now_unix())).await;
                    tokio::time::sleep(TICK).await;
                }
            }),
            Err(e) => {
                error!(error = %e, "off-host backups aren't watched: no runtime");
                board.put(failed(
                    "the server isn't watching its backups; its log says why",
                ));
            }
        }
    };
    std::thread::Builder::new()
        .name("backup-watch".into())
        .spawn(run)
        .context("starting the backup watch")?;
    Ok(())
}

/// Run `look`; if it panics, that is what the board says until the next.
async fn guarded(board: &BackupBoard, look: impl Future<Output = ()>) {
    if AssertUnwindSafe(look).catch_unwind().await.is_err() {
        error!("off-host backups: looking at them failed in the server");
        board.put(failed(
            "the server failed while looking at its backups; its log says why",
        ));
    }
}

/// Nothing was seen, but `why`.
fn failed(why: &str) -> BackupStatus {
    BackupStatus {
        alerts: vec![why.into()],
        ..BackupStatus::default()
    }
}

impl Watch {
    pub(super) fn new(
        setup: ReportsSetup,
        store: Store,
        files: FilesSource,
        board: Arc<BackupBoard>,
    ) -> Self {
        Self {
            store,
            files,
            key: setup.key,
            asked: setup.watch_token_sha256.is_some(),
            bucket: setup.bucket,
            outbox: Outbox::new(setup.dir),
            set_aside: setup.set_aside,
            disks: false,
            board,
            said: HashMap::new(),
        }
    }

    pub(super) fn with_disks(self, disks: bool) -> Self {
        Self { disks, ..self }
    }

    /// Take in what the keeper left, look at everything, and put up what was seen.
    pub(super) async fn look(&mut self, now: u64) {
        let (status, lines) = self.see(now).await.unwrap_or_else(|e| {
            error!(error = %format!("{e:#}"), "off-host backups: can't tell how they stand");
            let text = "the server can't tell how its backups stand; its log says why";
            (BackupStatus::default(), vec![lines::line("unseen", text)])
        });
        self.say(&lines, now);
        let told = lines.into_iter().filter(|l| l.outside);
        self.board.put(BackupStatus {
            alerts: told.map(|l| l.text).collect(),
            ..status
        });
    }

    async fn see(&mut self, now: u64) -> Result<(BackupStatus, Vec<Line>)> {
        let mut state = self.store.keeper_state()?;
        let before = state.clone();
        let key = self.key.as_ref().map(|k| k.to_string());
        if state.key != key || state.on_since == 0 {
            state = KeeperState {
                key,
                on_since: now,
                emails: state.emails,
                uncopied: state.uncopied,
                disks_on_since: state.disks_on_since,
                ..KeeperState::default()
            };
        }
        let mut refused = Vec::new();
        if let Some(key) = self.key.clone() {
            if let Err(e) = self.take_in(&key, &mut state, now) {
                refused.push(format!("{e:#}"));
            }
            refused.extend(self.outbox.refusals());
        }
        for (received, ..) in &mut state.emails {
            if is_to_come(*received, now) {
                *received = now;
            }
        }
        let svc = self.files.get().cloned();
        let svc = svc.as_deref();
        let since = state.disks_on_since.filter(|t| !is_to_come(*t, now));
        state.disks_on_since = self.disks.then(|| since.unwrap_or(now));
        let expect = items::Expect {
            aside: &self.set_aside,
            disks_for: state.disks_on_since.map(|t| now.saturating_sub(t)),
        };
        let looked = items::look(&self.store, svc, &mut state, expect, now).await?;
        // Kept for as long as the same one may come again.
        let unfinished = state.last.as_ref().is_some_and(|l| !l.deleting.is_none());
        let fresh = |(received, ..): &(u64, u64, Email)| now.abs_diff(*received) < EMAIL_TOLD_SECS;
        state.emails.retain(|e| unfinished || fresh(e));
        if state != before {
            self.store.put_keeper_state(&state)?;
        }
        let mut lines = lines::lines(&state, &refused, &looked.problems, now);
        if self.asked && self.key.is_none() {
            lines.insert(0, lines::no_reports());
        }
        let (problems, problems_left_out) = lines::shared(looked.problems, MOST_PROBLEMS);
        let status = BackupStatus {
            looked_unix: Some(now),
            reports_on: self.key.is_some(),
            last_report: state.last.as_ref().map(seen),
            refused,
            control_store_sent_unix: self.store.control_store_sent_unix()?,
            items: looked.items,
            problems,
            problems_left_out,
            set_aside: looked.set_aside,
            large_deletions: state
                .emails
                .iter()
                .filter(|e| fresh(e))
                .map(large)
                .collect(),
            ..BackupStatus::default()
        };
        Ok((status, lines))
    }

    /// Take every report not yet taken, oldest first. One that went before it was read was replaced
    /// or cleared away, so a later one is there.
    fn take_in(&mut self, key: &ReportVerifier, state: &mut KeeperState, now: u64) -> Result<()> {
        let mut vanished = None;
        for _ in 0..LISTINGS {
            let before = vanished;
            for seq in self.outbox.newer(state.last.as_ref().map(|l| l.seq))? {
                match self.outbox.read(seq, key, &self.bucket, now) {
                    Seen::Taken(report) => {
                        self.take(*report, state, now)?;
                        self.store.put_keeper_state(state)?;
                    }
                    Seen::Refused => {}
                    Seen::Vanished => vanished = vanished.max(Some(seq)),
                }
            }
            if vanished == before {
                break;
            }
        }
        let taken = state.last.as_ref().map(|l| l.seq);
        if let Some(seq) = vanished.filter(|_| taken < vanished) {
            anyhow::bail!(
                "report {seq} went from the outbox unread, and no later one could be taken"
            );
        }
        Ok(())
    }

    /// An error means the report isn't taken, and is to be read again.
    fn take(&self, r: KeeperReport, state: &mut KeeperState, now: u64) -> Result<()> {
        // Which copies are there comes first: a good verdict counts only for one that is.
        let changed = self.store.record_copies_there(&r)?;
        // One checked at a time to come would outlast every later verdict.
        let known = r
            .verdicts
            .iter()
            .filter(|v| !is_to_come(v.checked_unix, now));
        let (control, mut copies): (Vec<_>, Vec<_>) =
            known.partition(|v| v.copy.record == names::CONTROL_STORE);
        let sent = self.store.control_store_version()?;
        control_copies::note(state, &r, &control, sent);
        // Called both good and bad, it is bad.
        let bad: HashSet<_> = copies.iter().filter(|v| !v.good).map(|v| &v.copy).collect();
        copies.retain(|v| !v.good || !bad.contains(&v.copy));
        let went = |copies: usize, files: [&FileIds; 2], others: usize| Went {
            copies: copies as u64,
            files: files.iter().map(|f| f.len() as u64).sum(),
            others: others as u64,
        };
        let gone = went(
            r.gone_copies.len(),
            [&r.gone, &r.gone_hourly],
            r.gone_others.len(),
        );
        let d = &r.deleting;
        let deleting = went(d.copies.len(), [&d.files, &d.hourly_files], d.others.len());
        let mut recorded = Recorded::default();
        for some in copies.chunks(VERDICTS_AT_ONCE) {
            self.record(some, &mut recorded);
        }
        info!(
            report = r.seq,
            good = recorded.good,
            bad = recorded.bad,
            unknown = recorded.unknown,
            ?gone,
            ?deleting,
            copies_changed = changed,
            "off-host backups: a keeper report taken in"
        );
        let (mut own, mut about): (Vec<_>, Vec<_>) = r
            .alerts
            .into_iter()
            .partition(|a| matches!(a, Alert::Keeper { .. }));
        let all = own.len() + about.len();
        own.truncate(MOST_OWN);
        about.truncate(MOST_ABOUT_THINGS);
        for a in &mut own {
            if let Alert::Keeper { message } = a {
                clip(message, MESSAGE_BYTES);
            }
        }
        own.append(&mut about);
        let mut deletion = r.deletion;
        if let Deletion::Blocked(why) = &mut deletion {
            why.truncate(MOST_OWN);
            why.iter_mut().for_each(|w| clip(w, MESSAGE_BYTES));
        }
        // Both reports of a run carry its email, and so may each run until the deletion is done.
        let unfinished = state.last.as_ref().is_some_and(|l| !l.deleting.is_none());
        if let Some(email) = r.large_deletion {
            let told = |(_, run, e): &(u64, u64, Email)| {
                (*run == r.run_unix && *e == email) || (unfinished && same_but_dates(e, &email))
            };
            if !state.emails.iter().any(told) {
                state.emails.push((now, r.run_unix, email));
            }
        }
        state.last = Some(TakenReport {
            seq: r.seq,
            run_unix: r.run_unix,
            received_unix: now,
            deletion,
            kept: r.kept,
            gone,
            deleting,
            alerts_left_out: (all - own.len()) as u64,
            alerts: own,
        });
        Ok(())
    }

    /// Record `verdicts` together; if that fails, one by one, so that a row which can't be read
    /// costs only its own. One that failed comes again with the next report.
    fn record(&self, verdicts: &[&Verdict], seen: &mut Recorded) {
        let row = |v: &&Verdict| {
            let (record, version) = (v.copy.record.clone(), v.copy.version_id.clone());
            let found = CopyVerdict {
                good: v.good,
                checked_unix: v.checked_unix,
                newest_may_be_missing: v.newest_may_be_missing,
                whole_store: v.whole_store,
            };
            (record, version, found)
        };
        let rows: Vec<_> = verdicts.iter().map(row).collect();
        let rows: Vec<_> = rows
            .iter()
            .map(|(r, v, found)| (r.as_str(), v.as_str(), *found))
            .collect();
        if let Ok(all) = self.store.record_copy_verdicts(&rows) {
            for (v, outcome) in verdicts.iter().zip(all) {
                seen.note(v, outcome);
            }
            return;
        }
        for (v, row) in verdicts.iter().zip(rows) {
            match self.store.record_copy_verdicts(&[row]) {
                Ok(outcome) => seen.note(v, outcome[0]),
                Err(e) => error!(record = row.0, error = %format!("{e:#}"),
                    "off-host backups: a verdict couldn't be recorded"),
            }
        }
    }

    /// Log each line not logged in the last day; one that ended is forgotten.
    fn say(&mut self, lines: &[Line], now: u64) {
        let before = std::mem::take(&mut self.said);
        for l in lines {
            let last = before.get(&l.key).copied();
            let recent = last.filter(|at| now.abs_diff(*at) < SAY_AGAIN_SECS);
            if recent.is_none() {
                error!(alert = %l.text, "off-host backups need a look");
            }
            self.said.insert(l.key.clone(), recent.unwrap_or(now));
        }
    }
}

/// Cut `text` to `most` bytes, between characters.
fn clip(text: &mut String, most: usize) {
    text.truncate(text.floor_char_boundary(most));
}

/// What came of a report's verdicts.
#[derive(Default)]
struct Recorded {
    good: usize,
    bad: usize,
    unknown: usize,
}

impl Recorded {
    fn note(&mut self, v: &Verdict, outcome: VerdictOutcome) {
        match outcome {
            VerdictOutcome::Recorded if v.good => self.good += 1,
            VerdictOutcome::Recorded => {
                self.bad += 1;
                if self.bad <= MOST_BAD_LOGGED {
                    error!(record = %v.copy.record, why = v.why.as_deref().unwrap_or(""),
                        "off-host backups: the keeper found a copy bad");
                }
            }
            VerdictOutcome::UnknownCopy => self.unknown += 1,
            _ => {}
        }
    }
}

/// Whether two emails tell of the same: the keeper writes the day into each.
fn same_but_dates(a: &Email, b: &Email) -> bool {
    fn words(text: &str) -> impl Iterator<Item = &str> {
        let date = |w: &str| {
            let w = w.trim_end_matches(|c: char| c.is_ascii_punctuation());
            let shape = |(i, c): (usize, u8)| match i {
                4 | 7 => c == b'-',
                _ => c.is_ascii_digit(),
            };
            w.len() == 10 && w.bytes().enumerate().all(shape)
        };
        text.split_whitespace().filter(move |w| !date(w))
    }
    a.subject == b.subject && words(&a.body).eq(words(&b.body))
}

fn seen(r: &TakenReport) -> ReportSeen {
    let (deletion, blocked_by) = match &r.deletion {
        Deletion::On => ("on", vec![]),
        Deletion::Off => ("off", vec![]),
        Deletion::Blocked(why) => ("blocked", why.iter().map(|w| printable(w)).collect()),
    };
    let says = r.alerts.iter().filter_map(|a| match a {
        Alert::Keeper { message } => Some(message),
        _ => None,
    });
    let stored = |h: Held| Stored {
        copies: h.copies,
        files: h.files,
        bytes: h.bytes,
    };
    ReportSeen {
        run_unix: r.run_unix,
        received_unix: r.received_unix,
        deletion: deletion.into(),
        blocked_by,
        nightly: r.kept.map(|k| stored(k.nightly)),
        hourly: r.kept.map(|k| stored(k.hourly)),
        says: says.map(|m| printable(m)).collect(),
        says_left_out: r.alerts_left_out,
        gone: r.gone,
        deleting: r.deleting,
    }
}

fn large((_, run_unix, email): &(u64, u64, jkbase_backup::report::Email)) -> LargeDeletion {
    LargeDeletion {
        run_unix: *run_unix,
        subject: email.subject.clone(),
        body: email.body.clone(),
    }
}

#[cfg(test)]
mod deletion_tests;
#[cfg(test)]
pub(super) mod tests;

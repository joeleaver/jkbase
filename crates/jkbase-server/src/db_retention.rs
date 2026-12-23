//! Which of a project's local managed-DB backups stay, and when the next automatic one is due.
//! Pure decisions over the catalogue's rows; `db_ops` and
//! `db_backup_loop` act on them.
//!
//! **A backup placed by `restore-db`** ([`DbBackup::off_host`]) is kept until it is restored, then
//! ages like the rest, from that day. Meanwhile the project's new, empty database is backed up
//! every night: had the placed one counted, those would push the lost data out. That holds from
//! the moment its file is whole, though its row isn't finished yet: the off-host copy may be gone
//! by then. There is at most one per off-host copy (its id is made of the copy's), and
//! `restore-db --discard` or the project's end removes it.

use jkbase_control::store::{BackupStatus, DbBackup, Store};
use std::cmp::Reverse;

/// Retained COMPLETE backups per project (retention bound; the store cap
/// [`Store::MAX_DB_BACKUPS_PER_PROJECT`] is the backstop).
const KEEP: usize = 14;
/// The age at which a managed DB is due for an automatic backup.
const INTERVAL_MS: u64 = 24 * HOUR_MS;
const HOUR_MS: u64 = 60 * 60 * 1000;
/// The pause after the first failure in a row, after the second, and so on; after more than these,
/// the last. A hiccup costs half an hour. A project whose backups never work wakes its VM and
/// takes its turn five times more than one whose do, then once a day.
const PAUSES_MS: [u64; 6] = [
    HOUR_MS / 2,
    HOUR_MS,
    2 * HOUR_MS,
    4 * HOUR_MS,
    8 * HOUR_MS,
    INTERVAL_MS,
];
/// Retained Failed rows per project: the rows are all that counts the failures, so as many as there
/// are pauses. They don't take a Complete one's place, nor, with [`KEEP`], reach the cap.
const FAILED_KEEP: usize = PAUSES_MS.len();

/// Retained damaged ones per project whose file is there, the newest: they take no good one's place,
/// and are of no use, but their owner sees what became of them, and they too count as failures.
/// One whose file is gone takes no room, and that may come back: it stays as long as it would have
/// if it were good, while [`KEEP`] newer ones, good or not, aren't there.
const DAMAGED_KEEP: usize = PAUSES_MS.len();
const _: () = assert!(KEEP + KEEP + FAILED_KEEP + DAMAGED_KEEP < Store::MAX_DB_BACKUPS_PER_PROJECT);

/// The backups to delete, newest first: Complete, damaged and Failed ones past their bound, and
/// what a crash left `Pending`. The damaged ones are to be looked at again before: nothing is
/// deleted for its mark alone (`db_backup_prune`). An in-flight one is never deleted out from under
/// its running pull. `has_file`: its file, which only a whole one gets, is there.
pub(crate) fn to_prune(
    mut backups: Vec<DbBackup>,
    now_ms: u64,
    has_file: impl Fn(&DbBackup) -> bool,
) -> Vec<DbBackup> {
    backups.sort_by_key(|b| Reverse(b.retained_from_ms()));
    let (mut good, mut damaged, mut failed) = (0, 0, 0);
    // Complete ones, good or damaged.
    let mut whole = 0;
    backups.retain(|b| {
        let keep = match b.status {
            BackupStatus::Complete if b.is_waiting() => true,
            BackupStatus::Complete if b.is_damaged() => {
                whole += 1;
                if has_file(b) {
                    damaged += 1;
                    damaged <= DAMAGED_KEEP
                } else {
                    whole <= KEEP
                }
            }
            BackupStatus::Complete => {
                whole += 1;
                good += 1;
                good <= KEEP
            }
            // `restore-db` runs only while the server doesn't, so it was cut off.
            BackupStatus::Pending if b.off_host.is_some() => has_file(b),
            BackupStatus::Pending => {
                now_ms.saturating_sub(b.created_at_ms) < Store::BACKUP_STALE_MS
            }
            BackupStatus::Failed => {
                failed += 1;
                failed <= FAILED_KEEP
            }
        };
        !keep
    });
    backups
}

/// Whether an automatic backup is due: a day after the last good one began, or, if attempts failed
/// since, after a pause that grows with their number ([`PAUSES_MS`]). `Some` if so, with that
/// number. One damaged since is not good: the next is due as if it had never been. If it was within
/// a day of being made, it counts as a failure: a disk that spoils each new one would else have
/// them made without end. One that went bad later says nothing of those made now. A placed backup is
/// no attempt: it says nothing of the database the project has now.
///
/// `copy_bad_unix`: when the newest copy off this host was found bad, if it was. A backup begun by
/// then doesn't last its day, so one new one is made for each finding, after the same pauses if it fails.
pub(crate) fn failures_before(
    backups: &[DbBackup],
    copy_bad_unix: Option<u64>,
    now_ms: u64,
) -> Option<usize> {
    fn began<'a>(
        of: &'a [DbBackup],
        is: impl Fn(&DbBackup) -> bool + 'a,
    ) -> impl Iterator<Item = u64> + 'a {
        let own = of.iter().filter(|b| b.off_host.is_none());
        own.filter(move |b| is(b)).map(|b| b.created_at_ms)
    }
    let good = began(backups, DbBackup::is_good).max();
    let spoilt = |b: &DbBackup| {
        let soon = |at: u64| at.saturating_sub(b.created_at_ms) < INTERVAL_MS;
        b.is_damaged() && b.damaged_at_ms.is_some_and(soon)
    };
    let since = began(backups, move |b| {
        b.status == BackupStatus::Failed || spoilt(b)
    })
    .filter(|at| good.is_none_or(|g| *at > g));
    let (failures, last) = since.fold((0, None), |(n, last), at| (n + 1, last.max(Some(at))));
    let past = |at: Option<u64>, pause| at.is_none_or(|at| now_ms.saturating_sub(at) >= pause);
    let pause = PAUSES_MS[failures.clamp(1, PAUSES_MS.len()) - 1];
    // A good one lasts its day, though an owner's own attempt failed after it.
    let lasting = good.filter(|at| copy_bad_unix.is_none_or(|bad| at / 1000 > bad));
    (past(lasting, INTERVAL_MS) && past(last, pause)).then_some(failures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::OffHostCopy;

    const DAY: u64 = INTERVAL_MS;
    const NOW: u64 = 1000 * DAY;

    fn taken_here(id: &str, created_at_ms: u64, status: BackupStatus) -> DbBackup {
        DbBackup {
            backup_id: id.into(),
            project_id: "p".into(),
            tenant_id: "t".into(),
            created_at_ms,
            size_bytes: 1,
            object_key: format!("p/{id}.tar"),
            manifest_summary: String::new(),
            status,
            off_host: None,
            sha256: None,
            checked_at_ms: None,
            damaged_at_ms: None,
        }
    }

    fn placed(id: &str, created_at_ms: u64, restored_at_ms: Option<u64>) -> DbBackup {
        DbBackup {
            off_host: Some(OffHostCopy {
                record: format!("record-{id}"),
                restored_at_ms,
            }),
            ..taken_here(id, created_at_ms, BackupStatus::Complete)
        }
    }

    fn pruned(of: &[DbBackup]) -> Vec<String> {
        let mut ids: Vec<_> = to_prune(of.to_vec(), NOW, |b| b.backup_id != "cut")
            .into_iter()
            .map(|b| b.backup_id)
            .collect();
        ids.sort();
        ids
    }

    fn nights(n: u64) -> Vec<DbBackup> {
        let night = |i| taken_here(&format!("n{i:02}"), NOW - i * DAY, BackupStatus::Complete);
        (0..n).map(night).collect()
    }

    #[test]
    fn a_placed_backup_waits_however_many_nights_pass() {
        let mut all = nights(14);
        all.push(placed("lost", NOW - 100 * DAY, None));
        // Nor does it cost the new database one of its own.
        assert_eq!(pruned(&all), [] as [&str; 0]);
        all.extend(nights(16).split_off(14));
        assert_eq!(pruned(&all), ["n14", "n15"]);
    }

    fn damaged(of: DbBackup) -> DbBackup {
        DbBackup {
            damaged_at_ms: Some(NOW),
            ..of
        }
    }

    /// However many newer ones went bad, as many good ones are kept.
    #[test]
    fn a_damaged_backup_takes_no_good_ones_place() {
        let mut all = nights(20);
        for bad in &mut all[..6] {
            *bad = damaged(bad.clone());
        }
        assert_eq!(pruned(&all), [] as [&str; 0]);
        for bad in &mut all[6..8] {
            *bad = damaged(bad.clone());
        }
        assert_eq!(pruned(&all), ["n06", "n07"]);
        // All that is left of a lost database, whose file may be brought back.
        all.push(damaged(placed("lost", NOW - 100 * DAY, None)));
        assert_eq!(pruned(&all), ["n06", "n07"]);
    }

    /// As when a folder was away, and a new one was begun in its place.
    #[test]
    fn a_backup_whose_file_is_gone_stays_as_long_as_a_good_one() {
        let mut all = nights(16);
        for gone in &mut all[2..] {
            *gone = damaged(gone.clone());
        }
        let ids = |of: Vec<DbBackup>| of.into_iter().map(|b| b.backup_id).collect::<Vec<_>>();
        assert_eq!(ids(to_prune(all, NOW, |_| false)), ["n14", "n15"]);
    }

    #[test]
    fn a_backup_is_due_when_the_last_was_damaged() {
        let mut all = nights(2);
        assert_eq!(failures_before(&all, None, NOW), None);
        // After a pause, had the damage come at once.
        all[0] = damaged(all[0].clone());
        assert_eq!(failures_before(&all, None, NOW), None);
        assert_eq!(failures_before(&all, None, NOW + HOUR_MS / 2), Some(1));
        // At once, if those made now may well stay good.
        let mut all = nights(14);
        for (i, bad) in all.iter_mut().enumerate() {
            *bad = damaged(bad.clone());
            bad.created_at_ms = NOW - (i as u64 + 1) * DAY;
        }
        assert_eq!(failures_before(&all, None, NOW), Some(0));
    }

    /// Each is found damaged as soon as it is made.
    #[test]
    fn a_disk_that_spoils_every_backup_is_given_pauses_that_grow_to_a_day() {
        let (mut all, mut now, mut gaps) = (nights(2).split_off(1), NOW, Vec::new());
        for i in 0..9 {
            let from = now;
            while failures_before(&all, None, now).is_none() {
                now += HOUR_MS / 4;
            }
            gaps.push((now - from) as f64 / HOUR_MS as f64);
            let mut bad = taken_here(&format!("b{i}"), now, BackupStatus::Complete);
            bad.damaged_at_ms = Some(now + 1);
            all.push(bad);
            let gone = to_prune(all.clone(), now, |_| true);
            all.retain(|b| gone.iter().all(|g| g.backup_id != b.backup_id));
        }
        assert_eq!(gaps, [0.0, 0.5, 1.0, 2.0, 4.0, 8.0, 24.0, 24.0, 24.0]);
    }

    #[test]
    fn once_restored_it_ages_from_that_day() {
        let restored = NOW - 5 * DAY - 1;
        let mut all = nights(14);
        all.push(placed("lost", NOW - 100 * DAY, Some(restored)));
        assert_eq!(pruned(&all), ["n13"]);
        let mut all = nights(6);
        all.extend((0..8).map(|i| taken_here(&format!("m{i}"), NOW - i, BackupStatus::Complete)));
        all.push(placed("lost", NOW - 100 * DAY, Some(restored)));
        assert_eq!(pruned(&all), ["lost"]);
    }

    #[test]
    fn what_was_cut_off_goes_and_what_runs_stays() {
        let mut cut = placed("cut", NOW, None);
        cut.status = BackupStatus::Pending;
        // Its file is whole: only its row was left to finish.
        let mut whole = placed("whole", NOW - 100 * DAY, None);
        whole.status = BackupStatus::Pending;
        let stale = NOW - Store::BACKUP_STALE_MS;
        let all = [
            cut,
            whole,
            taken_here("runs", stale + 1, BackupStatus::Pending),
            taken_here("stale", stale, BackupStatus::Pending),
            taken_here("f0", NOW, BackupStatus::Failed),
            taken_here("f1", NOW - 1, BackupStatus::Failed),
            taken_here("f2", NOW - 2, BackupStatus::Failed),
            taken_here("f3", NOW - 3, BackupStatus::Failed),
            taken_here("f4", NOW - 4, BackupStatus::Failed),
            taken_here("f5", NOW - 5, BackupStatus::Failed),
            taken_here("f6", NOW - 6, BackupStatus::Failed),
        ];
        assert_eq!(pruned(&all), ["cut", "f6", "stale"]);
        assert_eq!(pruned(&[]), [] as [&str; 0]);
    }

    #[test]
    fn a_backup_is_due_a_day_after_the_last_whatever_was_placed() {
        assert_eq!(failures_before(&[], None, NOW), Some(0));
        for restored in [None, Some(NOW)] {
            let placed = [placed("lost", NOW - 1, restored)];
            assert_eq!(failures_before(&placed, None, NOW), Some(0));
        }
        let last = |at, status| [taken_here("a", at, status)];
        let good = BackupStatus::Complete;
        assert_eq!(failures_before(&last(NOW - DAY + 1, good), None, NOW), None);
        assert_eq!(failures_before(&last(NOW - DAY, good), None, NOW), Some(0));
        let pending = last(NOW, BackupStatus::Pending);
        assert_eq!(failures_before(&pending, None, NOW), Some(0));
    }

    /// Every attempt fails, from a day after a good one on, and each leaves what pruning leaves.
    #[test]
    fn a_failed_one_is_retried_after_pauses_that_grow_to_a_day() {
        let mut all = vec![taken_here("good", NOW - DAY, BackupStatus::Complete)];
        let (mut now, mut gaps) = (NOW, Vec::new());
        for i in 0..12 {
            let from = now;
            while failures_before(&all, None, now).is_none() {
                now += HOUR_MS / 4;
            }
            gaps.push((now - from) as f64 / HOUR_MS as f64);
            all.push(taken_here(&format!("f{i:02}"), now, BackupStatus::Failed));
            let gone = to_prune(all.clone(), now, |_| true);
            all.retain(|b| gone.iter().all(|g| g.backup_id != b.backup_id));
            assert!(all.iter().any(|b| b.backup_id == "good"));
        }
        let day = 24.0;
        let want = [0.0, 0.5, 1.0, 2.0, 4.0, 8.0, day, day, day, day, day, day];
        assert_eq!(gaps, want);
        // One that works starts the count anew, and lasts its day.
        all.push(taken_here("works", now + 1, BackupStatus::Complete));
        assert_eq!(failures_before(&all, None, now + DAY), None);
        assert_eq!(failures_before(&all, None, now + 1 + DAY), Some(0));
    }

    /// An owner's own, before the nightly one is due.
    #[test]
    fn a_failure_soon_after_a_good_one_brings_nothing_forward() {
        let all = [
            taken_here("good", NOW - DAY + 2 * HOUR_MS, BackupStatus::Complete),
            taken_here("asked", NOW - DAY + 3 * HOUR_MS, BackupStatus::Failed),
        ];
        assert_eq!(failures_before(&all, None, NOW), None);
        assert_eq!(failures_before(&all, None, NOW + 2 * HOUR_MS), Some(1));
    }

    /// A copy found bad asks for one new backup now, and for no more once that is made.
    #[test]
    fn a_copy_found_bad_makes_one_new_backup_due() {
        let mut all = vec![taken_here("good", NOW - HOUR_MS, BackupStatus::Complete)];
        let bad = Some(NOW / 1000);
        assert_eq!(failures_before(&all, None, NOW), None);
        assert_eq!(failures_before(&all, bad, NOW), Some(0));
        let next = NOW + 2_000;
        all.push(taken_here("fails", next, BackupStatus::Failed));
        assert_eq!(failures_before(&all, bad, next), None, "pauses first");
        assert_eq!(failures_before(&all, bad, next + HOUR_MS), Some(1));
        all.push(taken_here("new", next + HOUR_MS, BackupStatus::Complete));
        assert_eq!(failures_before(&all, bad, next + 2 * HOUR_MS), None);
    }

    /// The one kept here is damaged and so is its copy: one new backup, not one for each finding,
    /// and a new one that is spoilt at once still waits its pause.
    #[test]
    fn a_damaged_backup_whose_copy_is_bad_makes_one_new_backup_due() {
        let bad = Some(NOW / 1000);
        let mut all = vec![taken_here("old", NOW - 2 * DAY, BackupStatus::Complete)];
        all[0].damaged_at_ms = Some(NOW);
        assert_eq!(failures_before(&all, bad, NOW), Some(0));
        let next = NOW + 2_000;
        all.push(taken_here("new", next, BackupStatus::Complete));
        assert_eq!(failures_before(&all, bad, next + HOUR_MS), None);
        all[1].damaged_at_ms = Some(next + 1);
        assert_eq!(failures_before(&all, bad, next + 1), None, "pauses first");
        assert_eq!(failures_before(&all, bad, next + HOUR_MS), Some(1));
    }
}

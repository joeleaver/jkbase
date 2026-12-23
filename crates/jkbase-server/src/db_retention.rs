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

/// Retained damaged ones per project, the newest: they are of no use unless their file is put back,
/// so they take no good one's place, but their owner sees what became of them.
const DAMAGED_KEEP: usize = 4;
const _: () = assert!(KEEP + FAILED_KEEP + DAMAGED_KEEP < Store::MAX_DB_BACKUPS_PER_PROJECT);

/// The backups to delete: Complete, damaged and Failed ones past their bound, and what a crash left
/// `Pending`. An in-flight one is never deleted out from under its running pull. `has_file`: its
/// file, which only a whole one gets, is there.
pub(crate) fn to_prune(
    mut backups: Vec<DbBackup>,
    now_ms: u64,
    has_file: impl Fn(&DbBackup) -> bool,
) -> Vec<DbBackup> {
    backups.sort_by_key(|b| Reverse(b.retained_from_ms()));
    let (mut complete, mut damaged, mut failed) = (0, 0, 0);
    backups.retain(|b| {
        let keep = match b.status {
            BackupStatus::Complete if b.is_waiting() => true,
            BackupStatus::Complete if b.is_damaged() => {
                damaged += 1;
                damaged <= DAMAGED_KEEP
            }
            BackupStatus::Complete => {
                complete += 1;
                complete <= KEEP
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
/// number. One damaged since is not good: the next is due as if it had never been. A placed backup
/// is no attempt: it says nothing of the database the project has now.
pub(crate) fn failures_before(backups: &[DbBackup], now_ms: u64) -> Option<usize> {
    let began = |is: fn(&DbBackup) -> bool| {
        let own = backups.iter().filter(|b| b.off_host.is_none());
        own.filter(move |b| is(b)).map(|b| b.created_at_ms)
    };
    let good = began(DbBackup::is_good).max();
    let since =
        began(|b| b.status == BackupStatus::Failed).filter(|at| good.is_none_or(|g| *at > g));
    let (failures, last) = since.fold((0, None), |(n, last), at| (n + 1, last.max(Some(at))));
    let past = |at: Option<u64>, pause| at.is_none_or(|at| now_ms.saturating_sub(at) >= pause);
    let pause = PAUSES_MS[failures.clamp(1, PAUSES_MS.len()) - 1];
    // A good one lasts its day, though an owner's own attempt failed after it.
    (past(good, INTERVAL_MS) && past(last, pause)).then_some(failures)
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
        assert_eq!(pruned(&all), ["n04", "n05"]);
        // All that is left of a lost database, whose file may be brought back.
        all.push(damaged(placed("lost", NOW - 100 * DAY, None)));
        assert_eq!(pruned(&all), ["n04", "n05"]);
    }

    #[test]
    fn a_backup_is_due_when_the_last_was_damaged() {
        let mut all = nights(2);
        assert_eq!(failures_before(&all, NOW), None);
        all[0] = damaged(all[0].clone());
        assert_eq!(failures_before(&all, NOW), Some(0));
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
        assert_eq!(failures_before(&[], NOW), Some(0));
        for restored in [None, Some(NOW)] {
            let placed = [placed("lost", NOW - 1, restored)];
            assert_eq!(failures_before(&placed, NOW), Some(0));
        }
        let last = |at, status| [taken_here("a", at, status)];
        let good = BackupStatus::Complete;
        assert_eq!(failures_before(&last(NOW - DAY + 1, good), NOW), None);
        assert_eq!(failures_before(&last(NOW - DAY, good), NOW), Some(0));
        let pending = last(NOW, BackupStatus::Pending);
        assert_eq!(failures_before(&pending, NOW), Some(0));
    }

    /// Every attempt fails, from a day after a good one on, and each leaves what pruning leaves.
    #[test]
    fn a_failed_one_is_retried_after_pauses_that_grow_to_a_day() {
        let mut all = vec![taken_here("good", NOW - DAY, BackupStatus::Complete)];
        let (mut now, mut gaps) = (NOW, Vec::new());
        for i in 0..12 {
            let from = now;
            while failures_before(&all, now).is_none() {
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
        assert_eq!(failures_before(&all, now + DAY), None);
        assert_eq!(failures_before(&all, now + 1 + DAY), Some(0));
    }

    /// An owner's own, before the nightly one is due.
    #[test]
    fn a_failure_soon_after_a_good_one_brings_nothing_forward() {
        let all = [
            taken_here("good", NOW - DAY + 2 * HOUR_MS, BackupStatus::Complete),
            taken_here("asked", NOW - DAY + 3 * HOUR_MS, BackupStatus::Failed),
        ];
        assert_eq!(failures_before(&all, NOW), None);
        assert_eq!(failures_before(&all, NOW + 2 * HOUR_MS), Some(1));
    }
}
